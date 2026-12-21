use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use config::registry::Registry;
use config::service::Settings;
use exthost::extension_development::{ExtensionDevelopment, ExtensionHostDebug};
use exthost::scan::scan_extension;
use exthost::session::ForwardedRequest;
use gpui::{AppContext, TestAppContext, VisualTestContext};
use serde_json::json;

use crate::debug::session::Session;
use crate::host_sync::HostSync;
use crate::languages::Languages;
use crate::quick_input::Event;
use crate::theme::load_theme;
use crate::uri::Uri;
use crate::windows_state::WindowState;
use crate::workbench::Workbench;

fn empty_window(cx: &mut TestAppContext) -> (gpui::Entity<Workbench>, gpui::AnyWindowHandle) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = load_theme(&[themes], "Dark Modern").unwrap();
    let user_data = std::env::temp_dir().join("rscode-switch-window-user");
    let settings = Arc::new(Mutex::new(Settings::load(Registry::with_extensions(&[]), user_data.clone(), None)));
    // Closing the last window saves the windows state on Linux and Windows (lifecycle.rs `save_windows_state`), which reads AppState.
    cx.update(|cx| {
        let shared_storage = Arc::new(Mutex::new(storage::Storage::in_memory()));
        cx.set_global(crate::AppState { args: Vec::new(), runtime: exthost::Runtime::Bun, user_data: user_data.clone(), app_root: app_root.clone(), builtins: Vec::new(), user_extensions_folder: user_data.join("extensions"), shared_storage });
    });
    let (workbench, vcx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root, None, Languages::new(&[]), settings, HostSync::new(std::sync::mpsc::channel().0), cx));
    vcx.run_until_parked();
    (workbench, vcx.update(|window, _| window.window_handle()))
}

/// rawDebugSession.ts `launchVsCode`: js-debug's `launchVSCode` opens an extension development window with the
/// debug flags, and the adapter hears it opened.
#[gpui::test]
fn launch_vs_code_opens_an_extension_development_window_with_the_debug_flags(cx: &mut TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let theme = load_theme(&[scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
    let (sender, host) = std::sync::mpsc::channel();
    let (workbench, vcx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root, None, Languages::new(&[]), crate::default_settings(), HostSync::new(sender), cx));
    let request = json!({ "type": "request", "seq": 3, "command": "launchVSCode", "arguments": {
        "args": [{ "prefix": "--debugId=s" }, { "prefix": "--inspect-brk-extensions=9229" }, { "prefix": "--extensionDevelopmentPath=", "path": { "$mid": 1, "scheme": "file", "path": "/tmp/ext" } }],
        "env": { "A": "1" },
    } });
    workbench.update_in(vcx, |workbench, window, cx| {
        workbench.debug.sessions.push(Session::new("s".into(), 1, json!({ "name": "Run Extension", "type": "pwa-extensionHost", "request": "launch" }), json!({}), None, json!({})));
        drop(workbench.handle_debug_request(ForwardedRequest { req: 1, proxy: "MainThreadDebugService", method: "$acceptDAMessage".into(), args: vec![json!(1), request] }, window, cx));
    });
    vcx.run_until_parked();
    let response = host.try_iter().find(|message| message.method == "$sendDAMessage").expect("the response").args[1].clone();
    assert_eq!((response["command"].clone(), response["success"].clone()), (json!("launchVSCode"), json!(true)));
    let opened: Vec<_> = vcx.windows().into_iter().filter_map(|handle| handle.downcast::<Workbench>()).filter_map(|handle| handle.read_with(vcx, |workbench, _| workbench.development.clone().map(|development| (development.extension_path, workbench.extension_host_debug.clone()))).ok().flatten()).collect();
    let env = [("A".to_owned(), "1".to_owned())].into_iter().collect();
    assert_eq!(opened, [(std::path::absolute("/tmp/ext").unwrap(), ExtensionHostDebug { port: Some(9229), break_on_start: true, debug_id: Some("s".into()), env })]);
}

/// debugService.ts `onDidEndAdapter` (#3905): the end of a 'Run Without Debugging' extension host session closes its
/// development window, and only that one.
#[gpui::test]
fn the_end_of_a_run_without_debugging_session_closes_its_extension_development_window(cx: &mut TestAppContext) {
    let (workbench, window) = empty_window(cx);
    let development = |debug_id: &str| crate::WindowRequest { development: Some(ExtensionDevelopment { extension_path: "/tmp/ext".into(), tests_path: None }), host_debug: ExtensionHostDebug { debug_id: Some(debug_id.into()), ..Default::default() }, ..Default::default() };
    cx.update(|cx| {
        open_request_window(development("s"), cx);
        open_request_window(development("another"), cx);
    });
    let vcx = &mut VisualTestContext::from_window(window, cx);
    workbench.update_in(vcx, |workbench, window, cx| {
        let mut session = Session::new("s".into(), 1, json!({ "name": "Run Extension", "type": "extensionHost", "request": "launch", "noDebug": true }), json!({}), None, json!({}));
        session.initialized = true;
        workbench.debug.sessions.push(session);
        workbench.session_ended("s", window, cx);
        let mut debugged = Session::new("another".into(), 2, json!({ "name": "Run Extension", "type": "extensionHost", "request": "launch" }), json!({}), None, json!({}));
        debugged.initialized = true;
        workbench.debug.sessions.push(debugged);
        workbench.session_ended("another", window, cx);
    });
    vcx.run_until_parked();
    let debug_ids: Vec<_> = vcx.windows().into_iter().filter_map(|handle| handle.downcast::<Workbench>()).filter_map(|handle| handle.read_with(vcx, |workbench, _| workbench.extension_host_debug.debug_id.clone()).ok()).collect();
    assert_eq!(debug_ids, [None, Some("another".to_owned())], "the debugging window and the other session's window stay");
}

/// nativeExtensionService.ts `_onExtensionHostExit`: an extension development window closes with its host, but not for
/// the exit of a host a restart replaced.
#[gpui::test]
fn an_extension_development_window_closes_when_its_current_host_exits(cx: &mut TestAppContext) {
    let (workbench, window) = empty_window(cx);
    let vcx = &mut VisualTestContext::from_window(window, cx);
    let replaced = workbench.update(vcx, |workbench, cx| {
        workbench.extension_development = true;
        let replaced = workbench.extension_host_started(cx);
        workbench.extension_host_started(cx);
        replaced
    });
    workbench.update_in(vcx, |workbench, window, cx| workbench.extension_host_exited(replaced, window, cx));
    vcx.run_until_parked();
    assert_eq!(vcx.windows().len(), 1, "a replaced host's exit leaves the window open");
    workbench.update_in(vcx, |workbench, window, cx| workbench.extension_host_exited(replaced + 1, window, cx));
    vcx.run_until_parked();
    assert_eq!(vcx.windows().len(), 0);
}

/// abstractExtensionService.ts `_doStopExtensionHosts` disposes the host's manager, whose exit then fires nothing: the
/// exit of a host stopped for a profile switch or a workspace does not close an extension development window.
#[gpui::test]
fn the_exit_of_a_stopped_host_leaves_an_extension_development_window_open(cx: &mut TestAppContext) {
    let (workbench, window) = empty_window(cx);
    let vcx = &mut VisualTestContext::from_window(window, cx);
    let start = workbench.update(vcx, |workbench, cx| {
        workbench.extension_development = true;
        let start = workbench.extension_host_started(cx);
        workbench.stop_extension_host(cx).detach();
        start
    });
    workbench.update_in(vcx, |workbench, window, cx| workbench.extension_host_exited(start, window, cx));
    vcx.run_until_parked();
    assert_eq!(vcx.windows().len(), 1);
}

/// `_doStopExtensionHosts` during the host's eager activations: the stopped host does not count as started once the
/// activations it was asked for end.
#[gpui::test]
fn a_host_stopped_during_its_activations_is_not_started(cx: &mut TestAppContext) {
    let (workbench, window) = empty_window(cx);
    let vcx = &mut VisualTestContext::from_window(window, cx);
    workbench.update(vcx, |workbench, cx| {
        let start = workbench.extension_host_started(cx);
        workbench.extension_host_activated(start, cx);
        workbench.stop_extension_host(cx).detach();
    });
    vcx.run_until_parked();
    assert!(!workbench.read_with(vcx, |workbench, _| workbench.host.started), "the stopped host counts as started");
}

/// `_doStopExtensionHosts` disposed a replaced host's manager: its late activations and its late exit leave `started`
/// to the new host, whose own activations set it.
#[gpui::test]
fn a_replaced_hosts_activations_leave_the_new_host_unstarted(cx: &mut TestAppContext) {
    let (workbench, window) = empty_window(cx);
    let vcx = &mut VisualTestContext::from_window(window, cx);
    let (replaced, current) = workbench.update(vcx, |workbench, cx| (workbench.extension_host_started(cx), workbench.extension_host_started(cx)));
    workbench.update(vcx, |workbench, cx| workbench.extension_host_activated(replaced, cx));
    vcx.run_until_parked();
    assert!(!workbench.read_with(vcx, |workbench, _| workbench.host.started), "the replaced host's activations started the new host");
    workbench.update(vcx, |workbench, cx| workbench.extension_host_activated(current, cx));
    vcx.run_until_parked();
    assert!(workbench.read_with(vcx, |workbench, _| workbench.host.started), "the new host's activations start it");
    workbench.update_in(vcx, |workbench, window, cx| workbench.extension_host_exited(replaced, window, cx));
    vcx.run_until_parked();
    assert!(workbench.read_with(vcx, |workbench, _| workbench.host.started), "the replaced host's late exit stopped the new host");
}

/// abstractExtensionService.ts `_onExtensionHostCrashOrExit` -> `_doStopExtensionHosts`: the exit of a window's current
/// host disposes the commands it registered (MainThreadCommands), in a window that is not for extension development too.
#[gpui::test]
fn the_exit_of_the_current_host_disposes_its_commands(cx: &mut TestAppContext) {
    let (workbench, window) = empty_window(cx);
    let vcx = &mut VisualTestContext::from_window(window, cx);
    let start = workbench.update(vcx, |workbench, cx| {
        let start = workbench.extension_host_started(cx);
        workbench.extension_host_activated(start, cx);
        start
    });
    workbench.update_in(vcx, |workbench, window, cx| {
        let register = ForwardedRequest { req: 1, proxy: "MainThreadCommands", method: "$registerCommand".into(), args: vec![json!("ext.cmd")] };
        drop(workbench.handle_host_request(register, window, cx));
    });
    vcx.run_until_parked();
    assert!(workbench.read_with(vcx, |workbench, _| workbench.commands.get("ext.cmd").is_some() && workbench.host.started));
    workbench.update_in(vcx, |workbench, window, cx| workbench.extension_host_exited(start, window, cx));
    vcx.run_until_parked();
    assert!(workbench.read_with(vcx, |workbench, _| workbench.commands.get("ext.cmd").is_none()), "the exited host's command is gone");
    assert!(!workbench.read_with(vcx, |workbench, _| workbench.host.started), "the exited host no longer counts as started");
    assert_eq!(vcx.windows().len(), 1, "the window stays");
}

/// localProcessExtensionHost.ts `attachSession` and debugService.ts `onAttachSession`: a debugged extension host's
/// start has the session that launched it attach to its inspector port on a new adapter.
#[gpui::test]
fn a_debugged_extension_host_start_attaches_its_session(cx: &mut TestAppContext) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let theme = load_theme(&[scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
    let (sender, host) = std::sync::mpsc::channel();
    let (workbench, vcx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root, None, Languages::new(&[]), crate::default_settings(), HostSync::new(sender), cx));
    workbench.update(vcx, |workbench, cx| {
        workbench.debug.sessions.push(Session::new("s".into(), 7, json!({ "name": "Run Extension", "type": "pwa-extensionHost", "request": "launch" }), json!({}), None, json!({})));
        let host_debug = ExtensionHostDebug { port: Some(9229), break_on_start: true, debug_id: Some("s".into()), env: Default::default() };
        workbench.extension_host_debug = host_debug;
        workbench.extension_host_started(cx);
    });
    vcx.run_until_parked();
    let messages: Vec<_> = host.try_iter().filter(|message| message.method.ends_with("DASession")).map(|message| (message.method, message.args[0].clone())).collect();
    let (handle, configuration) = workbench.read_with(vcx, |workbench, _| {
        let session = workbench.debug.session("s").unwrap();
        (session.handle, session.configuration.clone())
    });
    assert_eq!(messages, [("$stopDASession", json!(7)), ("$startDASession", json!(handle))]);
    assert_ne!(handle, 7);
    assert_eq!((configuration["request"].clone(), configuration["port"].clone()), (json!("attach"), json!(9229)));
}

/// `open_window_or_log` for a test: an empty workbench window with the request's files.
pub(crate) fn open_request_window(request: crate::WindowRequest, cx: &mut gpui::App) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let theme = load_theme(&[scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap()], "Dark Modern").unwrap();
    let opened = cx.open_window_sync(gpui::WindowOptions::default(), |window, cx| {
        cx.new(|cx| {
            let mut workbench = Workbench::new(theme, app_root, request.workspace, Languages::new(&[]), crate::default_settings(), HostSync::new(std::sync::mpsc::channel().0), cx);
            workbench.open_command_line_files(request.files, None, window, cx);
            workbench.set_request_identity(request.development, request.host_debug, request.remote_authority);
            // main.rs `open_window` resolves the window's profile from it.
            workbench.cli_profile = request.profile;
            workbench
        })
    });
    opened.unwrap();
}

/// windowActions.ts `BaseSwitchWindow`: each window with its close button, the next window active, and a row's
/// button closes that window.
#[gpui::test]
fn switch_window_lists_the_windows_and_closes_one_from_its_row(cx: &mut TestAppContext) {
    empty_window(cx);
    let (current, current_window) = empty_window(cx);
    let (_, last_window) = empty_window(cx);
    let vcx = &mut VisualTestContext::from_window(current_window, cx);
    current.update_in(vcx, |workbench, window, cx| _ = workbench.execute_command("workbench.action.switchWindow", vec![], window, cx));
    vcx.run_until_parked();
    let (rows, active, id) = current.read_with(vcx, |workbench, _| {
        let input = workbench.quick_inputs.current().expect("the window picker");
        let rows: Vec<(Option<String>, Option<String>)> = input.order.iter().map(|row| &input.rows[*row].item).map(|item| (item.description.clone(), item.buttons[0].codicon.clone())).collect();
        (rows, input.active_handles(), input.id)
    });
    assert_eq!(rows, [(None, Some("remove-close".into())), (Some("Current Window".into()), Some("window-active".into())), (None, Some("remove-close".into()))]);
    assert_eq!(active, [2]);
    current.update_in(vcx, |workbench, window, cx| workbench.switch_window_event(id, Event::TriggerItemButton(2, 0, None), window, cx));
    vcx.run_until_parked();
    let rows = current.read_with(vcx, |workbench, _| workbench.quick_inputs.current().map(|input| input.order.len()));
    assert_eq!(rows, Some(2), "`context.removeItem` drops the closed window's row");
    let open: Vec<_> = vcx.windows().into_iter().map(|window| window.window_id()).collect();
    assert!(!open.contains(&last_window.window_id()), "the last window closed");
    assert_eq!(open.len(), 2);
}

/// windowsMainService.ts `open` with `window.openFilesInNewWindow` `off`: a file from the command line or Finder opens
/// in the window whose folder holds it (`findWindowOnFile`), the nearest folder first, not in the last active window.
#[gpui::test]
fn a_file_opens_in_the_window_whose_folder_holds_it(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rscode-window-on-file-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("project/sub")).unwrap();
    std::fs::write(dir.join("project/top.txt"), "").unwrap();
    std::fs::write(dir.join("project/sub/deep.txt"), "").unwrap();
    empty_window(cx);
    for folder in ["project", "project/sub"] {
        cx.update(|cx| open_request_window(crate::WindowRequest { workspace: Some(config::workspace::Workspace::open(dir.join(folder))), ..Default::default() }, cx));
    }
    let top = dir.join("PROJECT/top.txt").to_string_lossy().into_owned();
    cx.update(|cx| super::start_open_window(vec![String::new(), top], "/".into(), false, false, cx));
    cx.update(|cx| crate::workbench::url_handler::open_system_urls(vec![Uri::file(&dir.join("project/sub/deep.txt").to_string_lossy()).to_string(false)], cx));
    cx.run_until_parked();
    let opened: Vec<(Option<PathBuf>, Option<String>)> = cx.update(|cx| {
        let workbenches = cx.windows().into_iter().filter_map(|handle| handle.downcast::<Workbench>()).filter_map(|handle| handle.entity(cx).ok());
        workbenches.map(|workbench| workbench.read(cx)).map(|workbench| (workbench.workspace().map(|workspace| workspace.folders[0].fs_path().to_path_buf()), workbench.editors.active().map(|editor| editor.document().path.file_name().unwrap().to_string_lossy().into_owned()))).collect()
    });
    assert_eq!(opened, [(None, None), (Some(dir.join("project")), Some("top.txt".into())), (Some(dir.join("project/sub")), Some("deep.txt".into()))]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A second launch of `args` from `cwd`.
fn launch(args: &[&str], cwd: &std::path::Path, cx: &mut TestAppContext) {
    let args = std::iter::once("").chain(args.iter().copied()).map(String::from).collect();
    cx.update(|cx| super::start_open_window(args, cwd.to_path_buf(), false, false, cx));
    cx.run_until_parked();
}

/// `of` every open window, sorted.
pub(crate) fn windows_by<T: Ord>(cx: &mut TestAppContext, of: impl Fn(&Workbench) -> T) -> Vec<T> {
    let mut windows: Vec<T> = cx.update(|cx| cx.windows().into_iter().filter_map(|handle| handle.downcast::<Workbench>()).filter_map(|handle| handle.entity(cx).ok()).map(|workbench| of(workbench.read(cx))).collect());
    windows.sort();
    windows
}

/// The open window whose remote authority is `authority`.
pub(crate) fn window_of(authority: Option<&str>, cx: &mut TestAppContext) -> gpui::WindowHandle<Workbench> {
    cx.update(|cx| cx.windows().into_iter().filter_map(|handle| handle.downcast::<Workbench>()).find(|handle| handle.read(cx).is_ok_and(|workbench| workbench.remote.authority.as_deref() == authority))).unwrap()
}

/// A window's remote authority and the file name of its active editor.
fn authority_and_editor(workbench: &Workbench) -> (Option<String>, Option<String>) {
    (workbench.remote.authority.clone(), workbench.editors.active().map(|editor| editor.document().path.file_name().unwrap().to_string_lossy().into_owned()))
}

/// windowsMainService.ts `open` of a second launch with `--remote`: that authority's window, a new one unless
/// `--reuse-window`, which replaces the last active one; never a local window on the paths.
#[gpui::test]
fn a_second_launch_with_a_remote_authority_opens_that_authoritys_window(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rscode-window-remote-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("project")).unwrap();
    empty_window(cx);
    let windows = |cx: &mut TestAppContext| windows_by(cx, |workbench| (workbench.remote.authority.clone(), workbench.workspace_location()));
    launch(&["--remote", "ssh-remote+a", "project"], &dir, cx);
    assert_eq!(windows(cx), [(None, None), (Some("ssh-remote+a".into()), None)]);
    launch(&["--reuse-window", "--profile", "rscode-remote-profile", "--folder-uri", "vscode-remote://ssh-remote+b/home/test"], &dir, cx);
    assert_eq!(windows(cx).len(), 2, "the last active window is replaced");
    assert!(windows(cx).contains(&(Some("ssh-remote+b".into()), None)));
    // `doOpenFolderOrWorkspace` passes `forceProfile` to the window it reuses.
    let profiles = windows_by(cx, |workbench| (workbench.remote.authority.clone(), workbench.cli_profile.name.clone()));
    assert!(profiles.contains(&(Some("ssh-remote+b".into()), Some("rscode-remote-profile".into()))), "{profiles:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// windowsMainService.ts `doOpen`: a local file or `--add` folder of a second launch goes to a local window
/// (`isEqualAuthority`), a new one for the file when only a remote window is open, never to the remote window.
#[gpui::test]
fn a_second_launch_with_a_local_file_skips_a_remote_window(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rscode-window-local-file-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("local.txt"), "").unwrap();
    cx.update(|cx| open_request_window(crate::WindowRequest { remote_authority: Some("ssh-remote+a".into()), ..Default::default() }, cx));
    cx.run_until_parked();
    // `--add` finds no local window to add to (`getLastActiveWindowForAuthority(undefined)`).
    cx.update(|cx| super::start_open_window(vec![String::new(), "--add".into(), dir.to_string_lossy().into_owned()], dir.clone(), false, false, cx));
    cx.run_until_parked();
    assert_eq!(windows_by(cx, Workbench::workspace_location), [None]);
    let file = dir.join("local.txt").to_string_lossy().into_owned();
    cx.update(|cx| super::start_open_window(vec![String::new(), "--reuse-window".into(), file], dir.clone(), false, false, cx));
    cx.run_until_parked();
    let windows = windows_by(cx, authority_and_editor);
    assert_eq!(windows, [(None, Some("local.txt".into())), (Some("ssh-remote+a".into()), None)]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// windowsMainService.ts `doOpen` opens a window per folder, whatever its authority: a second launch's `--folder-uri`
/// of another scheme beside a remote one opens too.
#[gpui::test]
fn a_second_launch_opens_a_virtual_folder_uri_beside_a_remote_one(cx: &mut TestAppContext) {
    empty_window(cx);
    launch(&["--folder-uri", "vscode-remote://ssh-remote+a/home/test", "--folder-uri", "memfs:/rscode-beside-remote"], &std::env::temp_dir(), cx);
    let windows = windows_by(cx, |workbench| (workbench.remote.authority.clone(), workbench.workspace().is_some()));
    assert_eq!(windows, [(None, false), (None, true), (Some("ssh-remote+a".into()), true)], "the remote folder opens in its window");
}

/// windowsMainService.ts `resolveOpenable` of a second launch with `--remote`: a `file` folder uri opens locally and
/// alone, a virtual one in a window on `--remote`'s authority; no empty remote window opens beside them.
#[gpui::test]
fn a_second_launchs_folder_uris_resolve_beside_remote(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rscode-window-remote-uris-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    empty_window(cx);
    let folder = crate::uri::Uri::file(&dir.to_string_lossy()).to_string(false);
    launch(&["--remote", "ssh-remote+a", "--folder-uri", &folder], &dir, cx);
    launch(&["--remote", "ssh-remote+a", "--folder-uri", "memfs:/rscode-remote-virtual"], &dir, cx);
    let windows = windows_by(cx, |workbench| (workbench.remote.authority.clone(), workbench.workspace().is_some()));
    assert_eq!(windows, [(None, false), (None, true), (Some("ssh-remote+a".into()), true)]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// launchMainService.ts `preferNewWindow: !args['reuse-window'] && !args.wait` and windowsMainService.ts
/// `shouldOpenNewWindow`: a remote window replaces the last active one with `--wait` or with
/// `window.openFoldersInNewWindow` `off`, and opens a new one with `on` despite `--wait`.
#[gpui::test]
fn a_remote_launch_follows_wait_and_open_folders_in_new_window(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rscode-window-remote-prefer-new-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    empty_window(cx);
    let authorities = |cx: &mut TestAppContext| windows_by(cx, |workbench| workbench.remote.authority.clone());
    launch(&["--wait", "--remote", "ssh-remote+a", "proj"], &dir, cx);
    assert_eq!(authorities(cx), [Some("ssh-remote+a".into())], "`--wait` reuses the last active window");
    let last = window_of(Some("ssh-remote+a"), cx);
    std::fs::create_dir_all(dir.join("User")).unwrap();
    std::fs::write(dir.join("User/settings.json"), r#"{ "window.openFoldersInNewWindow": "on" }"#).unwrap();
    let settings = config::service::Settings::load(config::registry::Registry::with_extensions(&[]), dir.join("User"), None);
    drop(last.update(cx, |workbench, _, _| workbench.settings = std::sync::Arc::new(std::sync::Mutex::new(settings))));
    launch(&["--wait", "--remote", "ssh-remote+b", "proj"], &dir, cx);
    assert_eq!(authorities(cx), [Some("ssh-remote+a".into()), Some("ssh-remote+b".into())], "`on` opens a new window");
    std::fs::remove_dir_all(dir).unwrap();
}

/// windowsMainService.ts `doExtractPathsFromCLI` without `--remote` and `doOpen`: a second launch's local file beside a
/// `vscode-remote` uri opens in a new local window after the remote one, not in the open local window
/// (`potentialNewWindowsCount`), and not in the remote window (`isEqualAuthority`).
#[gpui::test]
fn a_local_file_beside_a_remote_uri_opens_in_a_new_local_window(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rscode-window-beside-remote-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("local.txt"), "").unwrap();
    empty_window(cx);
    let args = ["", "--folder-uri", "vscode-remote://ssh-remote+a/home/test", "local.txt"].map(String::from).to_vec();
    cx.update(|cx| super::start_open_window(args, dir.clone(), false, false, cx));
    cx.run_until_parked();
    let windows = windows_by(cx, authority_and_editor);
    assert_eq!(windows, [(None, None), (None, Some("local.txt".into())), (Some("ssh-remote+a".into()), None)]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// launchMainService.ts "Start without file/folder arguments" of a second launch with `--remote --wait`: with
/// `--new-window` a new remote window holds the marker and deletes it as it closes (`handleWaitMarkerFile`). With
/// `--reuse-window` the last active window is only focused (`openExistingWindow`), here the local one.
#[gpui::test]
fn a_remote_wait_launch_deletes_its_marker_when_the_window_closes(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rscode-window-remote-wait-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    empty_window(cx);
    let marker = dir.join("marker");
    std::fs::write(&marker, "").unwrap();
    launch(&["--remote", "ssh-remote+test", "--new-window", "--wait", "--waitMarkerFilePath", marker.to_str().unwrap()], &dir, cx);
    let remote = window_of(Some("ssh-remote+test"), cx);
    assert!(marker.exists(), "the window waits");
    drop(remote.update(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.action.closeWindow", vec![], window, cx))));
    cx.run_until_parked();
    assert!(!marker.exists(), "closing the remote window deletes its marker");
    launch(&["--remote", "ssh-remote+test", "--reuse-window"], &dir, cx);
    assert_eq!(windows_by(cx, |workbench| workbench.remote.authority.clone()), [None], "the local window is focused, not replaced");
    std::fs::remove_dir_all(dir).unwrap();
}

/// Chromium keeps a Linux window's z-order level: the toggle sets `isWindowAlwaysOnTop` and toggles it back.
#[cfg(target_os = "linux")]
#[gpui::test]
fn always_on_top_toggles_the_context_key_on_linux(cx: &mut TestAppContext) {
    let (workbench, window) = empty_window(cx);
    let on_top = |cx: &mut TestAppContext| window.update(cx, |_, window, _| super::is_always_on_top(window)).unwrap();
    let toggle = |cx: &mut TestAppContext| window.update(cx, |_, window, cx| workbench.update(cx, |workbench, cx| _ = workbench.execute_command("workbench.action.toggleWindowAlwaysOnTop", vec![], window, cx))).unwrap();
    assert!(!on_top(cx));
    toggle(cx);
    assert!(on_top(cx));
    toggle(cx);
    assert!(!on_top(cx));
}

/// Opening a folder in the only window replaces that window via `Workbench::relaunch`, which must not quit the app
/// when GPUI's `QuitMode::Default` resolves to `LastWindowClosed` on Linux and Windows.
#[gpui::test]
fn relaunching_the_last_window_does_not_quit_the_app(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("rscode-relaunch-folder-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (workbench, window) = empty_window(cx);
    cx.update(|cx| cx.set_quit_mode(gpui::QuitMode::LastWindowClosed));
    window
        .update(cx, |_, window, cx| {
            workbench.update(cx, |workbench, cx| {
                workbench.open_window(vec![crate::workbench::workspace_actions::Openable::Workspace(dir.clone())], None, false, window, cx);
            });
        })
        .unwrap();
    cx.run_until_parked();
    assert!(!cx.did_quit(), "relaunching the only window must not quit the app");
    let locations: Vec<Option<PathBuf>> = cx.update(|cx| {
        cx.windows()
            .into_iter()
            .filter_map(|handle| handle.downcast::<Workbench>())
            .filter_map(|handle| handle.read(cx).ok().map(|workbench| workbench.workspace_location()))
            .collect()
    });
    assert_eq!(locations, [Some(dir.clone())]);
    #[cfg(not(target_os = "macos"))]
    {
        let handle = cx.windows().into_iter().find_map(|handle| handle.downcast::<Workbench>()).unwrap();
        handle
            .update(cx, |workbench, window, cx| {
                _ = workbench.execute_command("workbench.action.closeWindow", vec![], window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(cx.did_quit(), "closing the last window normally still quits on Linux and Windows");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// A scratch dir holding `p/sub/deep.txt`, a local folder on `p`, and a `vscode-vfs` folder at the same path.
fn local_and_vfs(name: &str) -> (PathBuf, config::workspace::Workspace, config::workspace::Workspace) {
    let dir = std::env::temp_dir().join(format!("rscode-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("p/sub")).unwrap();
    std::fs::write(dir.join("p/sub/deep.txt"), "").unwrap();
    let vfs = crate::vfs(&dir.join("p"));
    (dir.clone(), config::workspace::Workspace::folder(dir.join("p")), config::workspace::Workspace::open_uri(vfs))
}

fn open_workspace(workspace: &config::workspace::Workspace, cx: &mut TestAppContext) {
    cx.update(|cx| open_request_window(crate::WindowRequest { workspace: Some(workspace.clone()), ..Default::default() }, cx));
}

fn workbenches(cx: &mut TestAppContext) -> Vec<gpui::WindowHandle<Workbench>> {
    cx.update(|cx| cx.windows().into_iter().filter_map(|handle| handle.downcast::<Workbench>()).collect())
}

fn open_workspaces(cx: &mut TestAppContext) -> Vec<Option<config::workspace::Workspace>> {
    let handles = workbenches(cx);
    cx.update(|cx| handles.into_iter().map(|handle| handle.read(cx).unwrap().workspace().cloned()).collect())
}

/// windowImpl.ts `reload`: a window loads its own workspace again, so a folder of another scheme comes back by its
/// URI and a local folder at the same path by its path, reload after reload.
#[gpui::test]
fn reloading_a_window_reopens_its_folder_by_its_uri(cx: &mut TestAppContext) {
    let (dir, local, vfs) = local_and_vfs("reload-uri");
    open_workspace(&local, cx);
    open_workspace(&vfs, cx);
    for _ in 0..2 {
        for handle in workbenches(cx) {
            handle.update(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.action.reloadWindow", vec![], window, cx))).unwrap();
            cx.run_until_parked();
        }
        assert_eq!(open_workspaces(cx), [Some(local.clone()), Some(vfs.clone())]);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// windowsFinder.ts `findWindowOnWorkspaceOrFolder` compares URIs: a command line folder opens a window of its own
/// beside a folder of another scheme at its path, and the next time comes to that window.
#[gpui::test]
fn a_command_line_folder_does_not_reuse_a_window_of_another_scheme(cx: &mut TestAppContext) {
    let (dir, local, vfs) = local_and_vfs("cli-uri");
    open_workspace(&vfs, cx);
    for _ in 0..2 {
        cx.update(|cx| super::open_new_window(Some(dir.join("p")), cx));
        cx.run_until_parked();
        assert_eq!(open_workspaces(cx), [Some(vfs.clone()), Some(local.clone())]);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// windowsFinder.ts `findWindowOnFile` (`isEqualOrParent` of URIs): a local file opens in the window of the local
/// folder holding it, not in a deeper folder of another scheme at its path.
#[gpui::test]
fn a_file_opens_in_the_window_whose_local_folder_holds_it(cx: &mut TestAppContext) {
    let (dir, local, _) = local_and_vfs("window-on-file-uri");
    let sub = crate::vfs(&dir.join("p/sub"));
    open_workspace(&local, cx);
    open_workspace(&config::workspace::Workspace::open_uri(sub), cx);
    let deep = dir.join("p/sub/deep.txt").to_string_lossy().into_owned();
    cx.update(|cx| super::start_open_window(vec![String::new(), deep], "/".into(), false, false, cx));
    cx.run_until_parked();
    let handles = workbenches(cx);
    let active: Vec<Option<PathBuf>> = cx.update(|cx| handles.into_iter().map(|handle| handle.read(cx).unwrap().editors.active().map(|editor| editor.document().path.clone())).collect());
    assert_eq!(active, [Some(dir.join("p/sub/deep.txt")), None]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// `findWindowOnWorkspaceOrFolder` compares folder URIs: a window on a path `URI.file` rejects (four leading slashes) is
/// found by that path, and looking past it for another path does not panic.
#[gpui::test]
fn a_window_on_a_path_uri_file_rejects_is_found_by_its_path(cx: &mut TestAppContext) {
    open_workspace(&config::workspace::Workspace::folder(PathBuf::from("////x")), cx);
    let found = |path: &str| cx.update(|cx| super::window_on(Path::new(path), None, cx).is_some());
    assert_eq!((found("////x"), found("/x")), (true, false));
}

/// windowsMainService.ts `doGetPathsFromLastSession` and `resolveOpenable`: a window of the last session on a folder of
/// another scheme comes back on its URI without a disk check, one on a missing local folder does not.
#[gpui::test]
fn a_folder_of_another_scheme_comes_back_from_the_last_session(cx: &mut TestAppContext) {
    let (dir, local, _) = local_and_vfs("restore-uri");
    let gone = Uri::file(&dir.join("gone").to_string_lossy());
    let vfs = crate::vfs(&dir.join("gone"));
    std::fs::create_dir_all(dir.join("User/globalStorage")).unwrap();
    let window = |folder: &Uri| WindowState { folder: Some(folder.clone()), ..Default::default() };
    crate::windows_state::save(&dir, None, &[window(local.folders[0].uri()), window(&gone), window(&vfs)], None);
    for window in crate::last_session_windows(&dir, false, false) {
        cx.update(|cx| open_request_window(crate::restored_request(window), cx));
    }
    let folders: Vec<(Uri, String, bool)> = open_workspaces(cx).into_iter().flatten().map(|workspace| (workspace.folders[0].uri().clone(), workspace.folders[0].name.clone(), workspace.file.is_none())).collect();
    assert_eq!(folders, [(local.folders[0].uri().clone(), "p".into(), true), (vfs, "gone".into(), true)], "the name is `basenameOrAuthority`");
    std::fs::remove_dir_all(dir).unwrap();
}

/// windowsMainService.ts `doResolveFilePath` sanitizes a command line path (extpath.ts `sanitizeFilePath`): `code p/`
/// and `code ./p/.` come to the window `code p` opened.
#[gpui::test]
fn a_command_line_folder_with_a_trailing_separator_finds_its_window(cx: &mut TestAppContext) {
    let (dir, local, _) = local_and_vfs("cli-sanitized");
    for arg in ["p", "p/", "./p/."] {
        cx.update(|cx| super::start_open_window(vec![String::new(), arg.into()], dir.clone(), false, false, cx));
        cx.run_until_parked();
    }
    assert_eq!(open_workspaces(cx), [Some(local)]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// `doGetPathsFromLastSession` resolves each window through `doResolveFilePath` before `doOpen` drops duplicates: a
/// stored folder URI or workspace file spelled with `.` comes back once beside its plain spelling, and one with a
/// trailing separator comes back on its sanitized path.
#[test]
fn a_window_of_the_last_session_comes_back_once_on_its_sanitized_path() {
    let (dir, local, _) = local_and_vfs("restore-sanitized");
    std::fs::create_dir_all(dir.join("User/globalStorage")).unwrap();
    std::fs::write(dir.join("w.code-workspace"), "{}").unwrap();
    std::fs::write(dir.join("v.code-workspace"), "{}").unwrap();
    let folder = |path: &Path| WindowState { folder: Some(Uri::file(&path.to_string_lossy())), ..Default::default() };
    let file = |path: PathBuf| WindowState { workspace: Some(path), ..Default::default() };
    let workspace = dir.join("w.code-workspace");
    let alone = dir.join("v.code-workspace");
    let stored = [folder(&dir.join("p").join(".").join("")), folder(&dir.join("p")), file(dir.join(".").join("w.code-workspace")), file(workspace.clone()), file(alone.join(""))];
    crate::windows_state::save(&dir, None, &stored, None);
    let restored: Vec<_> = crate::last_session_windows(&dir, false, false).into_iter().map(|window| crate::restored_request(window).workspace.unwrap()).collect();
    let locations: Vec<_> = restored.iter().map(|workspace| (workspace.folders.first().map(|folder| folder.uri().clone()), workspace.file.clone().map(PathBuf::into_os_string))).collect();
    assert_eq!(locations, [(Some(local.folders[0].uri().clone()), None), (None, Some(workspace.into_os_string())), (None, Some(alone.into_os_string()))]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Before paths were sanitized `code .` stored `<cwd>/.`, and the window's id hashed those bytes: on restore its hot-exit
/// backups move to the sanitized folder's id, and workspace storage already under that id stays as it is.
#[test]
fn a_window_stored_with_a_dot_keeps_its_hot_exit_backups() {
    let (dir, local, _) = local_and_vfs("restore-dot-backups");
    assert_eq!(super::super::command_line::USER_DATA.get_or_init(|| dir.clone()), &dir, "the one test that sets it");
    std::fs::create_dir_all(dir.join("User/globalStorage")).unwrap();
    let given = dir.join("p").join(".");
    let old = exthost::session::workspace_id(&config::workspace::Workspace::folder(given.clone()));
    let new = exthost::session::workspace_id(&local);
    assert_ne!(old, new);
    crate::backups::write(&dir.join("Backups").join(&old), &Uri::file(&dir.join("p/a.txt").to_string_lossy()), "", None, b"unsaved").unwrap();
    for (id, state) in [(&old, "old"), (&new, "new")] {
        std::fs::create_dir_all(dir.join("User/workspaceStorage").join(id)).unwrap();
        std::fs::write(dir.join("User/workspaceStorage").join(id).join("state.vscdb"), state).unwrap();
    }
    crate::windows_state::save(&dir, None, &[WindowState { folder: Some(Uri::file(&given.to_string_lossy())), ..Default::default() }], None);
    let restored: Vec<_> = crate::last_session_windows(&dir, false, false).into_iter().map(|window| crate::restored_request(window).workspace.unwrap()).collect();
    assert_eq!(restored, [local]);
    assert_eq!(crate::backups::list(&dir.join("Backups").join(&new)).len(), 1, "the backup is under the restored window's id");
    let state = |id: &str| std::fs::read_to_string(dir.join("User/workspaceStorage").join(id).join("state.vscdb")).unwrap();
    assert_eq!((state(&old), state(&new)), ("old".into(), "new".into()), "nothing is overwritten");
    std::fs::remove_dir_all(dir).unwrap();
}
