//! The `vscode-remote` file system of a remote window (remoteFileSystemProviderClient.ts over the server's
//! `remoteFilesystem` channel, diskFileSystemProviderServer.ts): every call carries `vscode-remote` uris, which the
//! server's uri transformer maps to its own `file` ones, and its errors keep the provider error names
//! (`EntryNotFound (FileSystemError)`) the file service reads. Watches are the channel's `watch` and `unwatch` calls with
//! the changes of its `fileChange` event (abstractDiskFileSystemProviderChannel.ts `SessionFileWatcher`).

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use files::{FileError, FileSystem, Resource, Stat};
use serde_json::{Value, json};

use crate::ipc::IpcValue;
use crate::management::{Management, RemoteError, Subscription};

/// remoteFileSystemProviderClient.ts `REMOTE_FILE_SYSTEM_CHANNEL_NAME`.
pub const CHANNEL: &str = "remoteFilesystem";
/// network.ts `Schemas.vscodeRemote`.
pub const SCHEME: &str = "vscode-remote";

/// `FileSystemProviderCapabilities.FileReadWrite`.
const FILE_READ_WRITE: u32 = 1 << 1;

/// The remote file system; clones share the connection.
#[derive(Clone)]
pub struct RemoteFileSystem {
    management: Management,
    /// `RemoteFileSystemProviderClient` adds `PathCaseSensitive` for a Linux server.
    case_sensitive: bool,
}

/// A resource as the `UriComponents` the server revives.
pub fn uri(resource: &Resource) -> IpcValue {
    IpcValue::Json(json!({ "$mid": 1, "scheme": resource.scheme, "authority": resource.authority, "path": resource.path, "query": resource.query, "fragment": "" }))
}

/// A `UriComponents` the server sent, as a resource.
pub fn resource(value: &Value) -> Resource {
    let text = |key: &str| value[key].as_str().unwrap_or_default().to_owned();
    Resource { scheme: text("scheme"), authority: text("authority"), path: text("path"), query: text("query") }
}

fn file_error(error: RemoteError) -> FileError {
    FileError { name: error.name, message: error.message, operation: None }
}

impl RemoteFileSystem {
    pub fn new(management: Management, case_sensitive: bool) -> Self {
        RemoteFileSystem { management, case_sensitive }
    }

    pub fn management(&self) -> &Management {
        &self.management
    }

    pub fn capabilities_bits(&self) -> u32 {
        let mut capabilities = FILE_READ_WRITE | files::FILE_FOLDER_COPY;
        if self.case_sensitive {
            capabilities |= files::PATH_CASE_SENSITIVE;
        }
        capabilities
    }

    fn call(&self, command: &str, args: Vec<IpcValue>) -> files::Result<IpcValue> {
        self.management.call(CHANNEL, command, IpcValue::Array(args)).map_err(file_error)
    }

    /// A call that a `cancelled` check can stop (`CancellationToken` of `readFile`).
    fn call_cancellable(&self, command: &str, args: Vec<IpcValue>, cancelled: &dyn Fn() -> bool) -> files::Result<IpcValue> {
        let (sender, receiver) = mpsc::channel();
        let id = self.management.call_with(CHANNEL, command, IpcValue::Array(args), move |result| {
            let _ = sender.send(result);
        });
        loop {
            match receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => return result.map_err(file_error),
                Err(RecvTimeoutError::Timeout) if cancelled() => {
                    self.management.cancel(id);
                    return Err(FileError { name: "Canceled".into(), message: "Canceled".into(), operation: None });
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(file_error(RemoteError { name: "Error".into(), message: "Connection closed".into() })),
            }
        }
    }

    fn call_done(&self, command: &str, args: Vec<IpcValue>) -> files::Result<()> {
        self.call(command, args).map(drop)
    }

    /// `realpath`: the target of links in the path.
    pub fn realpath(&self, resource: &Resource) -> files::Result<String> {
        match self.call("realpath", vec![uri(resource), IpcValue::Json(json!({ "strict": true }))]) {
            Ok(IpcValue::String(path)) => Ok(path),
            Ok(_) => Err(files::plain_error("Invalid realpath response")),
            Err(error) => Err(error),
        }
    }

    /// resourceLoading.ts `checkResolvedContainment`: check both paths before reading a webview resource.
    pub fn read_contained_file(&mut self, resource: Resource, roots: &[Resource]) -> files::Result<Vec<u8>> {
        let mut fs = self.clone();
        let resolved = match resolve_contained_resource(resource, roots, !self.case_sensitive, |resource| self.realpath(resource), |resource| {
            match fs.stat(resource) {
                Err(error) => files::provider_code(&error) == files::FILE_NOT_FOUND,
                Ok(_) => false,
            }
        }) {
            Ok(resolved) => resolved,
            Err(error) => return Err(error),
        };
        files::read_file(self, &resolved)
    }
}

fn valid_resource_path(path: &str) -> bool {
    path.starts_with('/') && !path.contains('\0') && !path.split('/').any(|segment| segment == "..")
}

fn path_below(path: &str, root: &str, ignore_case: bool) -> bool {
    let root = root.trim_end_matches('/');
    let below = |path: &str, root: &str| path.strip_prefix(root).is_some_and(|rest| rest.starts_with('/'));
    if ignore_case {
        below(&path.to_lowercase(), &root.to_lowercase())
    } else {
        below(path, root)
    }
}

/// The server accepts only its own paths. In particular, do not pass an untrusted query to its
/// `/vscode-resource` URI transformer. Read the resolved resource after checking the resolved roots.
fn resolve_contained_resource(
    mut resource: Resource,
    roots: &[Resource],
    ignore_case: bool,
    resolve: impl Fn(&Resource) -> files::Result<String>,
    mut is_missing: impl FnMut(&Resource) -> bool,
) -> files::Result<Resource> {
    let denied = || files::provider_error(files::NO_PERMISSIONS, "Resource is outside its allowed roots");
    if resource.scheme != SCHEME || !valid_resource_path(&resource.path) {
        return Err(denied());
    }
    let roots: Vec<_> = roots.iter().filter(|root| root.scheme == SCHEME && root.authority.eq_ignore_ascii_case(&resource.authority) && valid_resource_path(&root.path)).collect();
    if !roots.iter().any(|root| path_below(&resource.path, &root.path, ignore_case)) {
        return Err(denied());
    }
    resource.query.clear();
    let mut missing = None;
    loop {
        match resolve(&resource) {
            Ok(path) if valid_resource_path(&path) => {
                resource.path = path;
                break;
            }
            Ok(_) => return Err(denied()),
            Err(error) => {
                // A nonexistent file is a 404 only if its closest existing ancestor is still allowed.
                // stat also detects dangling links, so those cannot bypass the realpath check.
                if !is_missing(&resource) {
                    return Err(denied());
                }
                let parent = resource.dirname();
                if parent.path == resource.path || !roots.iter().any(|root| path_below(&parent.path, &root.path, ignore_case)) {
                    return Err(error);
                }
                missing.get_or_insert(error);
                resource = parent;
            }
        }
    }
    for root in roots {
        let root = Resource { scheme: resource.scheme.clone(), authority: resource.authority.clone(), path: root.path.clone(), query: String::new() };
        match resolve(&root) {
            // Compare the actual filesystem names, including on a case-sensitive macOS volume.
            Ok(path) if valid_resource_path(&path) && path_below(&resource.path, &path, false) => {
                return match missing {
                    Some(error) => Err(error),
                    None => Ok(resource),
                };
            }
            Ok(_) | Err(_) => continue,
        }
    }
    Err(denied())
}

impl FileSystem for RemoteFileSystem {
    fn capabilities(&mut self, scheme: &str) -> Option<u32> {
        (scheme == SCHEME).then(|| self.capabilities_bits())
    }

    fn stat(&mut self, resource: &Resource) -> files::Result<Stat> {
        let stat = self.call("stat", vec![uri(resource)])?.into_json();
        let number = |key: &str| stat[key].as_f64().unwrap_or_default() as u64;
        Ok(Stat { file_type: number("type") as u32, ctime: number("ctime"), mtime: number("mtime"), size: number("size"), permissions: stat["permissions"].as_u64().map(|bits| bits as u32) })
    }

    fn read_dir(&mut self, resource: &Resource) -> files::Result<Vec<(String, u32)>> {
        let entries = self.call("readdir", vec![uri(resource)])?.into_json();
        Ok(entries.as_array().into_iter().flatten().map(|entry| (entry[0].as_str().unwrap_or_default().to_owned(), entry[1].as_u64().unwrap_or_default() as u32)).collect())
    }

    fn read_file(&mut self, resource: &Resource, cancelled: &dyn Fn() -> bool) -> files::Result<Vec<u8>> {
        match self.call_cancellable("readFile", vec![uri(resource), IpcValue::Json(json!({ "atomic": false }))], cancelled) {
            Ok(IpcValue::Buffer(bytes)) => Ok(bytes),
            Ok(_) => Err(files::plain_error("Invalid readFile response")),
            Err(error) => Err(error),
        }
    }

    fn write_file(&mut self, resource: &Resource, content: &[u8], create: bool, overwrite: bool) -> files::Result<()> {
        let options = json!({ "create": create, "overwrite": overwrite, "unlock": false, "atomic": false });
        self.call_done("writeFile", vec![uri(resource), IpcValue::Buffer(content.to_vec()), IpcValue::Json(options)])
    }

    fn mkdir(&mut self, resource: &Resource) -> files::Result<()> {
        self.call_done("mkdir", vec![uri(resource)])
    }

    fn delete(&mut self, resource: &Resource, recursive: bool, use_trash: bool) -> files::Result<()> {
        self.call_done("delete", vec![uri(resource), IpcValue::Json(json!({ "recursive": recursive, "useTrash": use_trash, "atomic": false }))])
    }

    fn rename(&mut self, from: &Resource, to: &Resource, overwrite: bool) -> files::Result<()> {
        self.call_done("rename", vec![uri(from), uri(to), IpcValue::Json(json!({ "overwrite": overwrite }))])
    }

    fn copy(&mut self, from: &Resource, to: &Resource, overwrite: bool) -> files::Result<()> {
        self.call_done("copy", vec![uri(from), uri(to), IpcValue::Json(json!({ "overwrite": overwrite }))])
    }
}

/// `IFileChange.type`.
pub const CHANGE_UPDATED: u8 = 0;
pub const CHANGE_ADDED: u8 = 1;
pub const CHANGE_DELETED: u8 = 2;

/// One watch session on the server (`RemoteFileSystemProviderClient`'s `sessionId`), its changes delivered to the
/// callback given to `new`, on the connection's thread.
pub struct RemoteWatcher {
    fs: RemoteFileSystem,
    session: String,
    next_request: AtomicI32,
    _subscription: Subscription,
}

impl RemoteWatcher {
    pub fn new(fs: RemoteFileSystem, on_changes: impl Fn(Vec<(Resource, u8)>) + Send + Sync + 'static) -> Arc<Self> {
        let session = crate::connection::generate_uuid();
        let subscription = fs.management.listen(CHANNEL, "fileChange", IpcValue::Array(vec![IpcValue::String(session.clone())]), move |changes| {
            // A string is a log message of the server's watcher; arrays carry the changes.
            let Value::Array(changes) = changes.into_json() else { return };
            let changes: Vec<(Resource, u8)> = changes.iter().filter(|change| change.is_object()).map(|change| (resource(&change["resource"]), change["type"].as_u64().unwrap_or_default() as u8)).collect();
            if !changes.is_empty() {
                on_changes(changes);
            }
        });
        Arc::new(RemoteWatcher { fs, session, next_request: AtomicI32::new(0), _subscription: subscription })
    }

    /// `watch(sessionId, req, resource, opts)`: returns the request id `unwatch` takes.
    pub fn watch(&self, resource: &Resource, recursive: bool, excludes: &[String]) -> i32 {
        let request = self.next_request.fetch_add(1, Ordering::Relaxed);
        let options = json!({ "recursive": recursive, "excludes": excludes });
        self.fs.management.call_with(CHANNEL, "watch", IpcValue::Array(vec![IpcValue::String(self.session.clone()), IpcValue::Int(request), uri(resource), IpcValue::Json(options)]), |result| {
            if let Err(error) = result {
                eprintln!("[remote] watch failed: {error}");
            }
        });
        request
    }

    pub fn unwatch(&self, request: i32) {
        self.fs.management.call_with(CHANNEL, "unwatch", IpcValue::Array(vec![IpcValue::String(self.session.clone()), IpcValue::Int(request)]), drop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote_resource(path: &str) -> Resource {
        Resource { scheme: SCHEME.into(), authority: "ssh-remote+host".into(), path: path.into(), query: String::new() }
    }

    #[test]
    fn contained_read_resolves_the_resource_and_roots() {
        // A root itself may be a link. A link inside it may not escape the allowed directories.
        let roots = [remote_resource("/extension/webview"), remote_resource("/assets")];
        let resolve = |resource: &Resource| {
            assert!(resource.query.is_empty());
            let path = match resource.path.as_str() {
                "/extension/webview" => "/real/webview",
                "/extension/webview/script.js" => "/real/webview/script.js",
                "/extension/webview/logo.png" => "/assets/logo.png",
                "/extension/webview/escape" => "/private/secret",
                "/extension/webview/escape-dir" => "/private",
                "/extension/webview/escape-dir/image.png" => "/private/image.png",
                "/extension/webview/sibling" => "/real/webview-other/file",
                "/extension/webview/case" => "/real/Webview/file",
                "/extension/webview/subdir" => "/real/webview/subdir",
                "/extension/webview/missing" | "/extension/webview/subdir/missing" | "/extension/webview/escape-dir/missing" | "/extension/webview/dangling" => return Err(files::provider_error(files::FILE_NOT_FOUND, "missing")),
                path => path,
            };
            Ok(path.to_owned())
        };
        let missing = |resource: &Resource| resource.path.ends_with("/missing");
        let resource = Resource { query: "ignored=1".into(), ..remote_resource("/extension/webview/script.js") };
        assert_eq!(resolve_contained_resource(resource, &roots, false, resolve, missing), Ok(remote_resource("/real/webview/script.js")));
        assert_eq!(resolve_contained_resource(remote_resource("/extension/webview/logo.png"), &roots, false, resolve, missing), Ok(remote_resource("/assets/logo.png")));
        for (path, code) in [
            ("/extension/webview/escape", files::NO_PERMISSIONS),
            ("/extension/webview/escape-dir/image.png", files::NO_PERMISSIONS),
            ("/extension/webview/sibling", files::NO_PERMISSIONS),
            ("/extension/webview/case", files::NO_PERMISSIONS),
            ("/extension/webview/../secret", files::NO_PERMISSIONS),
            ("/extension/webview/escape-dir/missing", files::NO_PERMISSIONS),
            ("/extension/webview/dangling", files::NO_PERMISSIONS),
            ("/extension/webview/missing", files::FILE_NOT_FOUND),
            ("/extension/webview/subdir/missing", files::FILE_NOT_FOUND),
        ] {
            assert!(matches!(resolve_contained_resource(remote_resource(path), &roots, false, resolve, missing), Err(error) if files::provider_code(&error) == code), "{path}");
        }
    }

    #[test]
    fn contained_read_requires_the_same_remote_authority_and_a_resolved_root() {
        let roots = [remote_resource("/allowed")];
        let other = Resource { authority: "ssh-remote+other".into(), ..remote_resource("/allowed/file") };
        let local = Resource::file("/allowed/file");
        let resolve = |_: &Resource| -> files::Result<String> { Err(files::plain_error("unexpected realpath request")) };
        for resource in [other, local, remote_resource("/allowed-other/file"), remote_resource("allowed/file")] {
            assert!(matches!(resolve_contained_resource(resource, &roots, false, resolve, |_| false), Err(error) if files::provider_code(&error) == files::NO_PERMISSIONS));
        }
        let root_missing = |resource: &Resource| match resource.path.as_str() {
            "/allowed" => Err(files::provider_error(files::FILE_NOT_FOUND, "missing root")),
            path => Ok(path.to_owned()),
        };
        assert!(matches!(resolve_contained_resource(remote_resource("/allowed/file"), &roots, false, root_missing, |_| false), Err(error) if files::provider_code(&error) == files::NO_PERMISSIONS));
        assert!(matches!(resolve_contained_resource(remote_resource("/allowed/file"), &roots, false, |resource| if resource.path == "/allowed/file" { Ok(String::new()) } else { Ok(resource.path.clone()) }, |_| false), Err(error) if files::provider_code(&error) == files::NO_PERMISSIONS));
    }

    #[test]
    fn contained_read_uses_the_remote_path_case_for_lexical_containment() {
        let roots = [remote_resource("/Assets")];
        let resolve = |resource: &Resource| match resource.path.as_str() {
            "/assets/index.html" => Ok("/Assets/index.html".to_owned()),
            path => Ok(path.to_owned()),
        };
        assert_eq!(resolve_contained_resource(remote_resource("/assets/index.html"), &roots, true, resolve, |_| false), Ok(remote_resource("/Assets/index.html")));
        assert!(matches!(resolve_contained_resource(remote_resource("/assets/index.html"), &roots, false, resolve, |_| false), Err(error) if files::provider_code(&error) == files::NO_PERMISSIONS));
    }

    #[test]
    fn resources_go_as_uri_components_and_come_back() {
        let resource = Resource { scheme: SCHEME.into(), authority: "ssh-remote+host".into(), path: "/home/a b".into(), query: String::new() };
        let IpcValue::Json(value) = uri(&resource) else { panic!() };
        assert_eq!(value["authority"], "ssh-remote+host");
        assert_eq!(super::resource(&value), resource);
    }
}
