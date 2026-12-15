//! Search of a remote window's folders (P4 of port/notes.md "Remote (proposal)"): MainThreadSearch
//! (mainThreadSearch.ts) for the providers the remote extension host registers for `vscode-remote` (extHostSearch.ts
//! `_registerEHSearchProviders`: its ripgrep text search and its file search), and searchService.ts
//! `searchWithProviders` over them: a session per search, its matches as they come (`$handleFileMatch`,
//! `$handleTextMatch`), its end with the provider's answer.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use futures::channel::oneshot;
use gpui::{AppContext, Context};
use serde_json::{Value, json};

use super::Workbench;
use crate::commands::Outcome;

#[derive(Default)]
pub(crate) struct RemoteSearch {
    /// Provider handles by scheme.
    file_providers: HashMap<String, u64>,
    text_providers: HashMap<String, u64>,
    /// The matches of each running search session.
    sessions: HashMap<u64, UnboundedSender<Value>>,
    next_session: u64,
}

/// What a provider search hands back: its matches as they come, and its end (`ISearchCompleteStats`).
pub(crate) struct ProviderSearch {
    pub matches: UnboundedReceiver<Value>,
    pub done: oneshot::Receiver<Result<Value, Value>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchKind {
    File,
    Text,
}

impl Workbench {
    /// mainThreadSearch.ts.
    pub(crate) fn handle_search_request(&mut self, method: &str, args: &[Value]) -> Outcome {
        let arg = |index: usize| args.get(index).cloned().unwrap_or(Value::Null);
        if method.starts_with("$register") {
            eprintln!("[remote] search provider {method} {}", arg(1));
        }
        let search = &mut self.remote_search;
        match method {
            "$registerFileSearchProvider" => drop(search.file_providers.insert(arg(1).as_str().unwrap_or_default().to_owned(), arg(0).as_u64().unwrap_or_default())),
            "$registerTextSearchProvider" => drop(search.text_providers.insert(arg(1).as_str().unwrap_or_default().to_owned(), arg(0).as_u64().unwrap_or_default())),
            "$unregisterProvider" => {
                let handle = arg(0).as_u64();
                search.file_providers.retain(|_, registered| Some(*registered) != handle);
                search.text_providers.retain(|_, registered| Some(*registered) != handle);
            }
            "$handleFileMatch" | "$handleTextMatch" => {
                if let Some(sink) = arg(1).as_u64().and_then(|session| search.sessions.get(&session)) {
                    for item in arg(2).as_array().into_iter().flatten() {
                        let _ = sink.unbounded_send(item.clone());
                    }
                }
            }
            _ => {}
        }
        Outcome::done()
    }

    /// Whether the window's host searches `scheme` (`ISearchService.schemeHasFileSearchProvider`).
    pub(crate) fn has_search_provider(&self, kind: SearchKind, scheme: &str) -> bool {
        match kind {
            SearchKind::File => self.remote_search.file_providers.contains_key(scheme),
            SearchKind::Text => self.remote_search.text_providers.contains_key(scheme),
        }
    }

    /// searchService.ts `searchWithProviders` of one scheme: `$provideFileSearchResults` or `$provideTextSearchResults`
    /// with `raw_query`; `None` without a provider for the scheme.
    pub(crate) fn provider_search(&mut self, kind: SearchKind, scheme: &str, raw_query: Value, cx: &mut Context<Self>) -> Option<ProviderSearch> {
        let providers = match kind {
            SearchKind::File => &self.remote_search.file_providers,
            SearchKind::Text => &self.remote_search.text_providers,
        };
        let handle = *providers.get(scheme)?;
        let search = &mut self.remote_search;
        search.next_session += 1;
        let session = search.next_session;
        let (sink, matches) = unbounded();
        search.sessions.insert(session, sink);
        let method = match kind {
            SearchKind::File => "$provideFileSearchResults",
            SearchKind::Text => "$provideTextSearchResults",
        };
        let reply = self.host.call_cancellable("ExtHostSearch", method, vec![json!(handle), json!(session), raw_query]);
        let (finished, done) = oneshot::channel();
        cx.spawn(async move |workbench, cx| {
            let result = reply.await.unwrap_or_else(|_| Err(json!({ "message": "Canceled" })));
            // The matches the host sent before its answer are forwarded requests the window handles in turn.
            cx.background_executor().timer(Duration::from_millis(100)).await;
            let _ = workbench.update(cx, |workbench, _| workbench.remote_search.sessions.remove(&session));
            let _ = finished.send(result);
        })
        .detach();
        Some(ProviderSearch { matches, done })
    }
}

/// A `UriComponents` of the remote folder `root`.
fn folder_uri(root: &config::workspace::WorkspaceFolder) -> Value {
    let uri = root.uri();
    json!({ "$mid": 1, "scheme": uri.scheme, "authority": uri.authority, "path": uri.path })
}

/// `IRawFileQuery` / `IRawTextQuery` of `query` restricted to the folders of `roots` it searches: their uris for the
/// local paths the query builder resolved them to, `excludePattern` as `ExcludeGlobPattern[]`.
pub(crate) fn raw_query(kind: SearchKind, query: &search::query::Query, roots: &[&config::workspace::WorkspaceFolder]) -> Option<Value> {
    let folder_queries: Vec<Value> = query
        .folder_queries
        .iter()
        .filter_map(|folder_query| {
            let root = roots.iter().find(|root| root.fs_path() == folder_query.folder.as_path())?;
            let mut value = json!({ "folder": folder_uri(root), "disregardIgnoreFiles": folder_query.disregard_ignore_files, "disregardGlobalIgnoreFiles": folder_query.disregard_global_ignore_files, "disregardParentIgnoreFiles": folder_query.disregard_parent_ignore_files, "ignoreSymlinks": folder_query.ignore_symlinks });
            if let Some(name) = &folder_query.folder_name {
                value["folderName"] = json!(name);
            }
            if let Some(exclude) = &folder_query.exclude_pattern {
                value["excludePattern"] = json!([{ "pattern": exclude }]);
            }
            if let Some(include) = &folder_query.include_pattern {
                value["includePattern"] = json!(include);
            }
            if let Some(encoding) = &folder_query.file_encoding {
                value["fileEncoding"] = json!(encoding);
            }
            Some(value)
        })
        .collect();
    if folder_queries.is_empty() {
        return None;
    }
    let mut raw = json!({ "folderQueries": folder_queries, "ignoreGlobCase": query.ignore_glob_case, "usingSearchPaths": query.using_search_paths });
    if let Some(include) = &query.include_pattern {
        raw["includePattern"] = json!(include);
    }
    if let Some(exclude) = &query.exclude_pattern {
        raw["excludePattern"] = json!(exclude);
    }
    if let Some(max) = query.max_results {
        raw["maxResults"] = json!(max);
    }
    match kind {
        SearchKind::File => {
            raw["type"] = json!(1);
            raw["filePattern"] = json!(query.file_pattern.clone().unwrap_or_default());
            raw["sortByScore"] = json!(false);
        }
        SearchKind::Text => {
            let pattern = query.content_pattern.clone().unwrap_or_default();
            raw["type"] = json!(2);
            raw["contentPattern"] = json!({ "pattern": pattern.pattern, "isRegExp": pattern.is_reg_exp, "isCaseSensitive": pattern.is_case_sensitive, "isWordMatch": pattern.is_word_match, "isMultiline": pattern.is_multiline });
            let preview = query.preview_options.unwrap_or(search::query::DEFAULT_PREVIEW_OPTIONS);
            raw["previewOptions"] = json!({ "matchLines": preview.match_lines, "charsPerLine": preview.chars_per_line });
            raw["surroundingContext"] = json!(query.surrounding_context);
            if let Some(size) = query.max_file_size {
                raw["maxFileSize"] = json!(size);
            }
        }
    }
    Some(raw)
}

/// The local path the window keys a match of a remote folder by: the folder's `fs_path` joined with the path below it.
pub(crate) fn match_path(roots: &[&config::workspace::WorkspaceFolder], resource: &Value) -> Option<PathBuf> {
    let path = resource["path"].as_str()?;
    let root = roots.iter().filter(|root| root.uri().authority == resource["authority"].as_str().unwrap_or_default()).find(|root| {
        let base = root.uri().path.trim_end_matches('/');
        path == base || path.starts_with(&format!("{base}/"))
    })?;
    let relative = path.strip_prefix(root.uri().path.trim_end_matches('/')).unwrap_or_default().trim_start_matches('/');
    Some(match relative.is_empty() {
        true => root.fs_path().to_path_buf(),
        false => Path::new(root.fs_path()).join(relative),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_match_is_keyed_below_its_folder() {
        let folder = config::workspace::WorkspaceFolder::new(config::uri::Uri::parse("vscode-remote://ssh-remote+h/home/a/p").unwrap(), "p".into());
        let roots = [&folder];
        assert_eq!(match_path(&roots, &json!({ "scheme": "vscode-remote", "authority": "ssh-remote+h", "path": "/home/a/p/src/x.rs" })), Some(folder.fs_path().join("src/x.rs")));
        assert_eq!(match_path(&roots, &json!({ "scheme": "vscode-remote", "authority": "ssh-remote+h", "path": "/home/a/q/x.rs" })), None);
    }
}

impl Workbench {
    /// The workspace's remote folders.
    pub(crate) fn remote_roots(&self) -> Vec<config::workspace::WorkspaceFolder> {
        self.workspace().map(|workspace| workspace.folders.iter().filter(|folder| folder.uri().scheme == remote::fs::SCHEME).cloned().collect()).unwrap_or_default()
    }

    /// quickOpen's `createFileQueryCache` over the remote folders: every file the remote host's file search lists,
    /// as the Quick Open's file entries.
    pub(crate) fn remote_file_listing(&mut self, cx: &mut Context<Self>) -> Option<impl std::future::Future<Output = Vec<crate::anything_quick_access::FileEntry>> + Send + use<>> {
        let roots = self.remote_roots();
        if roots.is_empty() || !self.has_search_provider(SearchKind::File, remote::fs::SCHEME) {
            return None;
        }
        let paths: Vec<PathBuf> = roots.iter().map(|root| root.fs_path().to_path_buf()).collect();
        let settings = self.settings.clone();
        let query = search::query::file_query(&paths, &json!({ "filePattern": "", "sortByScore": true }), &|folder, key| {
            settings.lock().unwrap().get_value(Some(key), &config::configuration::Overrides { resource: Some(folder), ..Default::default() }).unwrap_or(Value::Null)
        });
        let raw = raw_query(SearchKind::File, &query, &roots.iter().collect::<Vec<_>>())?;
        let ProviderSearch { mut matches, done } = self.provider_search(SearchKind::File, remote::fs::SCHEME, raw, cx)?;
        Some(async move {
            use futures::StreamExt;
            let roots: Vec<&config::workspace::WorkspaceFolder> = roots.iter().collect();
            let mut files = Vec::new();
            while let Some(resource) = matches.next().await {
                let Some(path) = match_path(&roots, &resource) else { continue };
                let root = roots.iter().find(|root| path.starts_with(root.fs_path())).expect("match_path keys below a root");
                let relative_path = path.strip_prefix(root.fs_path()).unwrap_or(&path).to_string_lossy().into_owned();
                files.push(crate::anything_quick_access::FileEntry { relative_path, path });
            }
            if let Ok(Err(error)) = done.await {
                eprintln!("quick open remote file search: {error}");
            }
            files
        })
    }

    /// The path an editor keys `path`'s document by: a remote folder's file is `//authority/path` (editor.rs), a disk
    /// file its own path.
    pub(crate) fn document_path(&self, path: &Path) -> PathBuf {
        match self.folder.as_ref().and_then(|tree| tree.provider_resource(path)) {
            Some(resource) if !resource.authority.is_empty() => PathBuf::from(format!("//{}{}", resource.authority, resource.path)),
            Some(resource) => PathBuf::from(resource.path),
            None => path.to_path_buf(),
        }
    }

    /// The text search of the remote folders (searchService.ts `searchWithProviders` for `vscode-remote`): the
    /// matches as the search view's `(path, results)`, and the end.
    pub(crate) fn remote_text_search(&mut self, query: &search::query::Query, cx: &mut Context<Self>) -> Option<(UnboundedReceiver<(PathBuf, Vec<Value>)>, oneshot::Receiver<Result<Value, Value>>)> {
        let roots = self.remote_roots();
        let raw = raw_query(SearchKind::Text, query, &roots.iter().collect::<Vec<_>>())?;
        let ProviderSearch { mut matches, done } = self.provider_search(SearchKind::Text, remote::fs::SCHEME, raw, cx)?;
        let (sender, receiver) = unbounded();
        cx.background_spawn(async move {
            use futures::StreamExt;
            let roots: Vec<&config::workspace::WorkspaceFolder> = roots.iter().collect();
            while let Some(file) = matches.next().await {
                let Some(path) = match_path(&roots, &file["resource"]) else { continue };
                let results = file["results"].as_array().cloned().unwrap_or_default();
                let _ = sender.unbounded_send((path, results));
            }
        })
        .detach();
        Some((receiver, done))
    }
}
