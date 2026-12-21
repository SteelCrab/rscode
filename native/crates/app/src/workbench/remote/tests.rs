use std::path::Path;

use gpui::{Entity, TestAppContext, VisualTestContext};
use serde_json::{Value, json};

use super::{ConnectionState, remote_profile, truncate};
use crate::host_sync::{HostMessage, HostSync};
use crate::languages::Languages;
use crate::theme::load_theme;
use crate::workbench::Workbench;
use crate::workbench::host::tests::{window_of, windows_by};
use crate::workbench::layout::Part;
use crate::workbench::view_containers::REMOTE_EXPLORER;

/// A workbench whose host requests arrive on the receiver, in a window opened for `authority`.
fn remote_workbench<'a>(authority: Option<&str>, cx: &'a mut TestAppContext) -> (Entity<Workbench>, &'a mut VisualTestContext, std::sync::mpsc::Receiver<HostMessage>) {
    remote_workbench_on(authority, None, cx)
}

/// `remote_workbench` with a workspace.
fn remote_workbench_on<'a>(authority: Option<&str>, workspace: Option<config::workspace::Workspace>, cx: &'a mut TestAppContext) -> (Entity<Workbench>, &'a mut VisualTestContext, std::sync::mpsc::Receiver<HostMessage>) {
    let app_root = Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    let theme = load_theme(&[themes], "Dark Modern").unwrap();
    let (sender, host) = std::sync::mpsc::channel();
    let mut host_sync = HostSync::new(sender);
    host_sync.installed_extensions_registered = true;
    // A user folder of its own, so that a test can write a user setting (`window.dialogStyle`).
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let user = std::env::temp_dir().join(format!("rscode-remote-tests-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))).join("User");
    std::fs::create_dir_all(&user).unwrap();
    let settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), user, None)));
    let (workbench, cx) = cx.add_window_view(|_, cx| Workbench::new(theme, app_root.clone(), workspace, Languages::new(&[]), settings, host_sync, cx));
    workbench.update(cx, |workbench, _| {
        workbench.remote.authority = authority.map(String::from);
        workbench.update_remote_host_label();
    });
    (workbench, cx, host)
}

/// The text a window lays out. The test platform's `NoopTextSystem` paints no glyphs, but GPUI shapes a line
/// (`layout_line`) only for a text element a frame lays out, so the shaped strings are the drawn text. GPUI reuses a
/// line drawn unchanged in the frame before, so a test asserts the text a change brings, and checks what goes away
/// by its element's debug bounds.
#[derive(Default)]
struct DrawnText {
    lines: std::sync::Mutex<Vec<String>>,
}

impl DrawnText {
    /// Whether a line laid out since the last call contains `text`; forgets them.
    fn take_contains(&self, text: &str) -> bool {
        std::mem::take(&mut *self.lines.lock().unwrap()).iter().any(|line| line.contains(text))
    }
}

impl gpui::PlatformTextSystem for DrawnText {
    fn add_fonts(&self, fonts: Vec<std::borrow::Cow<'static, [u8]>>) -> anyhow::Result<()> {
        gpui::NoopTextSystem.add_fonts(fonts)
    }
    fn all_font_names(&self) -> Vec<String> {
        gpui::NoopTextSystem.all_font_names()
    }
    fn font_id(&self, descriptor: &gpui::Font) -> anyhow::Result<gpui::FontId> {
        gpui::NoopTextSystem.font_id(descriptor)
    }
    fn font_metrics(&self, font_id: gpui::FontId) -> gpui::FontMetrics {
        gpui::NoopTextSystem.font_metrics(font_id)
    }
    fn typographic_bounds(&self, font_id: gpui::FontId, glyph_id: gpui::GlyphId) -> anyhow::Result<gpui::Bounds<f32>> {
        gpui::NoopTextSystem.typographic_bounds(font_id, glyph_id)
    }
    fn advance(&self, font_id: gpui::FontId, glyph_id: gpui::GlyphId) -> anyhow::Result<gpui::Size<f32>> {
        gpui::NoopTextSystem.advance(font_id, glyph_id)
    }
    fn glyph_for_char(&self, font_id: gpui::FontId, ch: char) -> Option<gpui::GlyphId> {
        gpui::NoopTextSystem.glyph_for_char(font_id, ch)
    }
    fn glyph_raster_bounds(&self, params: &gpui::RenderGlyphParams) -> anyhow::Result<gpui::Bounds<gpui::DevicePixels>> {
        gpui::NoopTextSystem.glyph_raster_bounds(params)
    }
    fn rasterize_glyph(&self, params: &gpui::RenderGlyphParams, raster_bounds: gpui::Bounds<gpui::DevicePixels>) -> anyhow::Result<(gpui::Size<gpui::DevicePixels>, Vec<u8>)> {
        gpui::NoopTextSystem.rasterize_glyph(params, raster_bounds)
    }
    fn layout_line(&self, text: &str, font_size: gpui::Pixels, runs: &[gpui::FontRun]) -> gpui::LineLayout {
        self.lines.lock().unwrap().push(text.to_owned());
        gpui::NoopTextSystem.layout_line(text, font_size, runs)
    }
    fn recommended_rendering_mode(&self, font_id: gpui::FontId, font_size: gpui::Pixels) -> gpui::TextRenderingMode {
        gpui::NoopTextSystem.recommended_rendering_mode(font_id, font_size)
    }
}

/// A test on a `TestAppContext` whose windows record the text they lay out, run and torn down as `#[gpui::test]` does.
fn with_drawn_text(test: impl FnOnce(&mut TestAppContext, &DrawnText)) {
    let drawn = std::sync::Arc::new(DrawnText::default());
    let mut cx = TestAppContext::build_with_text_system(gpui::TestDispatcher::new(0), None, drawn.clone());
    test(&mut cx, &drawn);
    cx.run_until_parked();
    cx.update(|cx| {
        cx.background_executor().forbid_parking();
        cx.quit();
    });
    cx.run_until_parked();
}

/// The activity bar on top, whose items carry their container's id as a debug selector; its setting goes to `dir`.
fn top_activity_bar(workbench: &Entity<Workbench>, dir: &std::path::Path, cx: &mut VisualTestContext) {
    workbench.update(cx, |workbench, cx| {
        workbench.settings = std::sync::Arc::new(std::sync::Mutex::new(config::service::Settings::load(config::registry::Registry::with_extensions(&[]), dir.join("User"), None)));
        workbench.update_setting("workbench.activityBar.location", json!("top"));
        workbench.set_part_hidden(Part::SideBar, false, cx);
    });
}

/// open-remote-ssh's manifest with `views` (`contributes.views`), scanned from a fresh temp folder named after `name`.
fn resolver_extension(name: &str, views: Value) -> (std::path::PathBuf, exthost::scan::ScannedExtension) {
    let dir = std::env::temp_dir().join(format!("rscode-remote-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = json!({ "name": "open-remote-ssh", "publisher": "jeanp413", "version": "1.0.0", "engines": { "vscode": "^1.70.0" }, "enabledApiProposals": ["contribViewsRemote"], "contributes": { "views": views } });
    std::fs::write(dir.join("package.json"), manifest.to_string()).unwrap();
    let resolver = exthost::scan::scan_extension(&dir, false).unwrap();
    (dir, resolver)
}

/// Draws the window's next frame.
fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| {
        window.refresh();
        drop(window.draw(cx));
    });
}

/// The `$resolveAuthority` requests the host received since the last call.
fn resolve_requests(host: &std::sync::mpsc::Receiver<HostMessage>) -> Vec<HostMessage> {
    host.try_iter().filter(|message| message.method == "$resolveAuthority").collect()
}

fn ok(host: &str, port: u16) -> Result<Value, Value> {
    Ok(json!({ "type": "ok", "value": { "authority": { "authority": "ssh-remote+test", "connectTo": { "type": 0, "host": host, "port": port } }, "options": {}, "tunnelInformation": {} } }))
}

fn error(code: &str, message: &str, detail: Value) -> Result<Value, Value> {
    Ok(json!({ "type": "error", "error": { "code": code, "message": message, "detail": detail } }))
}

fn status_text(workbench: &Entity<Workbench>, cx: &mut VisualTestContext) -> Option<(String, bool)> {
    workbench.read_with(cx, |workbench, _| workbench.remote_status_entry().map(|entry| (entry.text, entry.show_progress)))
}

fn notifications(workbench: &Entity<Workbench>, cx: &mut VisualTestContext) -> Vec<String> {
    workbench.read_with(cx, |workbench, _| workbench.notifications.model.items.iter().map(|item| item.message.raw.clone()).collect())
}

fn remote_keys(workbench: &Entity<Workbench>, cx: &mut VisualTestContext) -> (Value, Value) {
    workbench.update_in(cx, |workbench, window, _| {
        let context = workbench.key_context(window);
        (context["remoteName"].clone(), context.get("remoteConnectionState").cloned().unwrap_or(Value::Null))
    })
}

/// abstractExtensionService.ts `_resolveAuthorityInitial` through the local host, then remoteIndicator.ts and
/// remoteAgentService.ts of a window that has no connection to the resolved server.
#[gpui::test]
fn remote_window_resolves_through_the_host_and_reports_that_it_cannot_connect(cx: &mut TestAppContext) {
    let (workbench, cx, host) = remote_workbench(Some("ssh-remote+test"), cx);
    // The resolver's `registerResourceLabelFormatter`, as open-remote-ssh's `SSH: <host>`.
    let formatter = json!({ "scheme": "vscode-remote", "authority": "ssh-remote+test", "formatting": { "label": "${path}", "separator": "/", "workspaceSuffix": "SSH: test" } });
    workbench.update_in(cx, |workbench, window, cx| {
        drop(workbench.register_label_formatter(&[json!(1), formatter], cx));
        workbench.resolve_remote_authority(window, cx);
    });
    cx.run_until_parked();
    assert_eq!(status_text(&workbench, cx), Some(("Opening Remote...".into(), true)));
    assert_eq!(remote_keys(&workbench, cx), (json!("ssh-remote"), json!("initializing")));

    // A temporary failure is retried with the next attempt.
    let first = resolve_requests(&host).pop().unwrap();
    assert_eq!((first.proxy, first.args.clone()), ("ExtHostExtensionService", vec![json!("ssh-remote+test"), json!(1)]));
    first.reply.unwrap().send(error("TemporarilyNotAvailable", "later", Value::Null)).unwrap();
    cx.run_until_parked();
    let second = resolve_requests(&host).pop().unwrap();
    assert_eq!(second.args[1], json!(2));
    second.reply.unwrap().send(ok("127.0.0.1", 40123)).unwrap();
    cx.run_until_parked();

    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.remote.state), ConnectionState::Disconnected);
    assert_eq!(status_text(&workbench, cx), Some(("$(alert) Disconnected from SSH: test".into(), false)));
    assert_eq!(remote_keys(&workbench, cx), (json!("ssh-remote"), json!("disconnected")));
    assert_eq!(
        notifications(&workbench, cx),
        ["Failed to connect to the remote extension host server (Error: Tests make no connection: RSCode does not connect to the remote extension host server at WebSocket(127.0.0.1:40123))"]
    );

    // Unregistered, the host label is the authority.
    workbench.update(cx, |workbench, cx| drop(workbench.unregister_label_formatter(&[json!(1)], cx)));
    assert_eq!(status_text(&workbench, cx), Some(("$(alert) Disconnected from ssh-remote+test".into(), false)));
}

/// remoteAgentService.ts: a resolver error is the notification's error, unless the resolver handled it
/// (`NotAvailable(message, true)`, as open-remote-ssh after its own modal error).
#[gpui::test]
fn remote_window_reports_the_resolver_error_unless_it_was_handled(cx: &mut TestAppContext) {
    for (reply, expected) in [
        (error("NoResolverFound", "No remote extension installed to resolve ssh-remote.", Value::Null), vec!["Failed to connect to the remote extension host server (Error: No remote extension installed to resolve ssh-remote.)".to_owned()]),
        (error("NotAvailable", "Connection refused", json!(true)), vec![]),
    ] {
        let (workbench, cx, host) = remote_workbench(Some("ssh-remote+test"), cx);
        workbench.update_in(cx, |workbench, window, cx| workbench.resolve_remote_authority(window, cx));
        cx.run_until_parked();
        resolve_requests(&host).pop().unwrap().reply.unwrap().send(reply).unwrap();
        cx.run_until_parked();
        assert!(resolve_requests(&host).is_empty());
        assert_eq!(notifications(&workbench, cx), expected);
        assert_eq!(status_text(&workbench, cx), Some(("$(alert) Disconnected from ssh-remote+test".into(), false)));
    }
}

/// abstractExtensionService.ts `_resolveAuthorityInitial` runs once: a later host's handshake while the first
/// resolve runs, or after it ended, sends no second `$resolveAuthority`; `_resolveAuthorityWithLogging` marks it.
#[gpui::test]
fn the_authority_resolves_once(cx: &mut TestAppContext) {
    let (workbench, cx, host) = remote_workbench(Some("vsr-resolve-once+test"), cx);
    workbench.update_in(cx, |workbench, window, cx| workbench.resolve_remote_authority(window, cx));
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| workbench.resolve_remote_authority(window, cx));
    cx.run_until_parked();
    let mut requests = resolve_requests(&host);
    assert_eq!(requests.len(), 1);
    requests.pop().unwrap().reply.unwrap().send(error("NoResolverFound", "none", Value::Null)).unwrap();
    cx.run_until_parked();
    workbench.update_in(cx, |workbench, window, cx| workbench.resolve_remote_authority(window, cx));
    cx.run_until_parked();
    assert!(resolve_requests(&host).is_empty());
    // `_resolveAuthorityWithLogging`'s marks, by the authority's prefix.
    let marks: Vec<String> = crate::perf::performance_marks()[0].1.iter().map(|(name, _)| name.clone()).filter(|name| name.ends_with("/vsr-resolve-once")).collect();
    assert_eq!(marks, ["code/willResolveAuthority/vsr-resolve-once", "code/didResolveAuthorityError/vsr-resolve-once"]);
}

/// nativeExtensionService.ts `_resolveAuthority`: `host:port` resolves without a resolver, loopback hosts without
/// asking.
#[gpui::test]
fn remote_window_of_a_direct_authority_skips_the_resolver(cx: &mut TestAppContext) {
    for (authority, error) in [("localhost:8000", "Tests make no connection: RSCode does not connect to the remote extension host server at WebSocket(localhost:8000)"), ("LOCALHOST:8000", "Tests make no connection: RSCode does not connect to the remote extension host server at WebSocket(LOCALHOST:8000)"), ("[::1]:8000", "Tests make no connection: RSCode does not connect to the remote extension host server at WebSocket([::1]:8000)")] {
        let (workbench, cx, host) = remote_workbench(Some(authority), cx);
        workbench.update_in(cx, |workbench, window, cx| workbench.resolve_remote_authority(window, cx));
        cx.run_until_parked();
        assert!(resolve_requests(&host).is_empty());
        assert_eq!(notifications(&workbench, cx), [format!("Failed to connect to the remote extension host server (Error: {error})")]);
        assert_eq!(remote_keys(&workbench, cx).0, json!(authority));
    }
}

/// nativeExtensionService.ts `_confirmDirectRemoteConnection`: a direct host that is not loopback resolves only once
/// the user allows it; refused, the resolve fails as `NotAvailable` (no retry) with upstream's message.
#[gpui::test]
fn a_direct_authority_that_is_not_loopback_asks_first(cx: &mut TestAppContext) {
    for (button, error) in [(1, "Connection to 'example.com:8000' was not allowed."), (0, "Tests make no connection: RSCode does not connect to the remote extension host server at WebSocket(example.com:8000)")] {
        let (workbench, cx, host) = remote_workbench(Some("example.com:8000"), cx);
        workbench.update(cx, |workbench, _| workbench.settings.lock().unwrap().update_value("window.dialogStyle", Some(&json!("custom")), config::service::Target::User, None, &[]).unwrap());
        workbench.update_in(cx, |workbench, window, cx| workbench.resolve_remote_authority(window, cx));
        cx.run_until_parked();
        let shown = workbench.read_with(cx, |workbench, _| workbench.dialogs.iter().map(|shown| (shown.dialog.message.clone(), shown.dialog.detail.clone(), shown.dialog.buttons.iter().map(|button| button.label.clone()).collect::<Vec<_>>())).collect::<Vec<_>>());
        let detail = "Code is about to connect to 'example.com:8000' to host a remote extension host. Only continue if you trust this server, as it will be able to run code and access files on your behalf.";
        assert_eq!(shown, [("Allow connecting to the remote server 'example.com:8000'?".to_owned(), Some(detail.to_owned()), vec!["Connect".to_owned(), "Cancel".to_owned()])]);
        assert!(notifications(&workbench, cx).is_empty(), "nothing resolves before the answer");
        workbench.update(cx, |workbench, cx| workbench.close_custom_dialog(button, cx));
        cx.run_until_parked();
        assert!(resolve_requests(&host).is_empty());
        assert_eq!(notifications(&workbench, cx), [format!("Failed to connect to the remote extension host server (Error: {error})")]);
        assert!(workbench.read_with(cx, |workbench, _| workbench.dialogs.is_empty()), "asked once");
    }
}

/// A local window: no `status.host`, `remoteName` and `remoteConnectionState` empty, and nothing to resolve.
#[gpui::test]
fn local_window_has_no_remote_state(cx: &mut TestAppContext) {
    let (workbench, cx, host) = remote_workbench(None, cx);
    workbench.update_in(cx, |workbench, window, cx| workbench.resolve_remote_authority(window, cx));
    cx.run_until_parked();
    assert!(resolve_requests(&host).is_empty());
    assert_eq!(status_text(&workbench, cx), None);
    assert_eq!(remote_keys(&workbench, cx), (json!(""), json!("")));
    cx.update(|window, cx| drop(window.draw(cx)));
    assert!(cx.debug_bounds("status-bar-entry-status.host").is_none());
}

/// tunnelView.ts's Forward a Port is in the Command Palette once the connection can forward ports, not before.
#[gpui::test]
fn forward_a_port_is_in_the_palette_of_a_connected_remote_window(cx: &mut TestAppContext) {
    let (workbench, cx, _host) = remote_workbench(Some("ssh-remote+test"), cx);
    let palette_has_forward = |workbench: &Entity<Workbench>, cx: &mut VisualTestContext| {
        workbench.update_in(cx, |workbench, window, _| {
            let context = workbench.key_context(window);
            crate::command_palette::enabled_commands(&workbench.quick_access.menu, &context, &workbench.commands).iter().any(|pick| pick.id == "remote.tunnel.forwardCommandPalette")
        })
    };
    assert!(!palette_has_forward(&workbench, cx), "no connection yet");
    let address = remote::connection::AddressProvider::new(remote::connection::Address { host: "127.0.0.1".into(), port: 1, connection_token: None });
    workbench.update(cx, |workbench, _| *workbench.remote.ports_slot.lock().unwrap() = Some(remote::tunnel::PortForwarder::new(address, remote::connection::Client::default())));
    assert!(palette_has_forward(&workbench, cx));
}

/// labelService.ts `findFormatting`: the longest matching authority glob, an extension's registered formatter
/// (`priority`) winning over an earlier one of the same length.
#[gpui::test]
fn remote_host_label_is_the_best_formatters_workspace_suffix(cx: &mut TestAppContext) {
    let (workbench, cx, _host) = remote_workbench(Some("ssh-remote+test"), cx);
    let formatter = |authority: &str, suffix: &str| json!({ "scheme": "vscode-remote", "authority": authority, "formatting": { "label": "${path}", "separator": "/", "workspaceSuffix": suffix } });
    workbench.update(cx, |workbench, cx| {
        drop(workbench.register_label_formatter(&[json!(1), formatter("ssh-remote+*", "SSH")], cx));
        drop(workbench.register_label_formatter(&[json!(2), formatter("wsl+*", "WSL")], cx));
        drop(workbench.register_label_formatter(&[json!(3), formatter("SSH-REMOTE+TEST", "SSH: test")], cx));
    });
    assert_eq!(status_text(&workbench, cx).unwrap().0, "Opening Remote...");
    workbench.update(cx, |workbench, _| workbench.remote.state = ConnectionState::Disconnected);
    assert_eq!(status_text(&workbench, cx).unwrap().0, "$(alert) Disconnected from SSH: test");
    workbench.update(cx, |workbench, cx| drop(workbench.unregister_label_formatter(&[json!(3)], cx)));
    assert_eq!(status_text(&workbench, cx).unwrap().0, "$(alert) Disconnected from SSH");
    // Of two of the same length, the later registration wins.
    workbench.update(cx, |workbench, cx| drop(workbench.register_label_formatter(&[json!(4), formatter("ssh-remote+*", "SSH: later")], cx)));
    assert_eq!(status_text(&workbench, cx).unwrap().0, "$(alert) Disconnected from SSH: later");
    // labelService.ts `findFormatting`: a formatter with a `home` labels paths under it, not the remote host.
    let mut home = formatter("ssh-remote+test", "SSH: home");
    home["home"] = json!("/home/test");
    workbench.update(cx, |workbench, cx| drop(workbench.register_label_formatter(&[json!(5), home], cx)));
    assert_eq!(status_text(&workbench, cx).unwrap().0, "$(alert) Disconnected from SSH: later");
}

/// remoteIndicator.ts `updateRemoteStatusIndicator` on `labelService.onDidChangeFormatters`: the host label is
/// computed as the formatters, the extensions contributing them (`resourceLabelFormattersExtPoint`) or the authority
/// change, and kept between them rather than looked up on every render.
#[gpui::test]
fn remote_host_label_follows_the_formatters_extensions_and_authority(cx: &mut TestAppContext) {
    let (workbench, cx, _host) = remote_workbench(Some("ssh-remote+test"), cx);
    let formatter = |authority: &str, suffix: &str| json!({ "scheme": "vscode-remote", "authority": authority, "formatting": { "label": "${path}", "separator": "/", "workspaceSuffix": suffix } });
    workbench.update(cx, |workbench, cx| {
        workbench.remote.state = ConnectionState::Disconnected;
        drop(workbench.register_label_formatter(&[json!(1), formatter("ssh-remote+*", "SSH")], cx));
    });
    assert_eq!(status_text(&workbench, cx).unwrap().0, "$(alert) Disconnected from SSH");
    // Formatters changed without a formatter event leave the computed label.
    workbench.update(cx, |workbench, _| workbench.remote.formatters.clear());
    assert_eq!(status_text(&workbench, cx).unwrap().0, "$(alert) Disconnected from SSH");
    let wsl = exthost::scan::ScannedExtension { id: "pub.wsl".into(), location: "/wsl".into(), description: std::sync::Arc::new(json!({ "contributes": { "resourceLabelFormatters": [formatter("wsl+*", "WSL")] } })) };
    workbench.update(cx, |workbench, cx| workbench.set_running_extensions(vec![wsl], cx));
    assert_eq!(status_text(&workbench, cx).unwrap().0, "$(alert) Disconnected from ssh-remote+test");
    workbench.update(cx, |workbench, _| workbench.set_request_identity(None, exthost::extension_development::ExtensionHostDebug::default(), Some("wsl+ubuntu".into())));
    assert_eq!(status_text(&workbench, cx).unwrap().0, "$(alert) Disconnected from WSL");
}

/// remoteIndicator.ts and remoteAgentService.ts `nls.localize` the indicator and the failure notification; a
/// disconnected entry has no tooltip (`renderRemoteStatusIndicator(text)`).
#[test]
fn remote_indicator_and_failure_message_are_localized() {
    with_drawn_text(|cx, drawn| {
        let _pack = crate::nls::test_pack::set(json!({
            "vs/workbench/contrib/remote/browser/remoteIndicator": { "host.open": "Remote wird geöffnet...", "disconnectedFrom": "Getrennt von {0}", "remoteHost": "Remotehost" },
            "vs/workbench/services/remote/electron-browser/remoteAgentService": { "connectionError": "Verbindung fehlgeschlagen (Fehler: {0})" },
        }));
        let (workbench, cx, _host) = remote_workbench(Some("localhost:8000"), cx);
        let entry = |workbench: &Entity<Workbench>, cx: &mut VisualTestContext| workbench.read_with(cx, |workbench, _| workbench.remote_status_entry().map(|entry| (entry.name, entry.tooltip)));
        draw(cx);
        assert!(drawn.take_contains("Remote wird geöffnet..."));
        assert_eq!(entry(&workbench, cx), Some(("Remotehost".into(), Some("Remote wird geöffnet...".into()))));
        workbench.update_in(cx, |workbench, window, cx| workbench.resolve_remote_authority(window, cx));
        draw(cx);
        let lines = drawn.lines.lock().unwrap().clone();
        assert!(drawn.take_contains("Getrennt von localhost:8000"), "{lines:?}");
        assert!(lines.iter().any(|line| line.contains("Verbindung fehlgeschlagen (Fehler: Tests make no connection: RSCode does not connect to the remote extension host server at WebSocket(localhost:8000))")), "the toast draws the notification: {lines:?}");
        assert_eq!(entry(&workbench, cx), Some(("Remotehost".into(), None)));
    });
}

/// label.test.ts "label caching": `registerCachedFormatter` puts the formatter first in the profile's cache, promotes
/// a re-registered one and keeps the 50 latest.
#[gpui::test]
fn registered_label_formatters_are_cached_in_the_profile(cx: &mut TestAppContext) {
    let (workbench, cx, _host) = remote_workbench(None, cx);
    let formatter = |scheme: &str| json!({ "formatting": { "label": format!("${{path}} ({scheme})"), "separator": "/" }, "scheme": scheme });
    let cached = |workbench: &Entity<Workbench>, cx: &mut VisualTestContext| {
        workbench.read_with(cx, |workbench, _| {
            let stored: Value = serde_json::from_str(workbench.profile_storage.lock().unwrap().get(super::FORMATTER_CACHE_KEY).unwrap()).unwrap();
            stored["formatters"].as_array().unwrap().iter().map(|formatter| formatter["scheme"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
        })
    };
    let register = |workbench: &Entity<Workbench>, scheme: &str, cx: &mut VisualTestContext| workbench.update(cx, |workbench, cx| drop(workbench.register_label_formatter(&[json!(0), formatter(scheme)], cx)));
    register(&workbench, "a", cx);
    assert_eq!(cached(&workbench, cx), ["a"]);
    register(&workbench, "b", cx);
    assert_eq!(cached(&workbench, cx), ["b", "a"]);
    register(&workbench, "a", cx);
    assert_eq!(cached(&workbench, cx), ["a", "b"], "promotes a formatter on re-register");
    register(&workbench, "a", cx);
    assert_eq!(cached(&workbench, cx), ["a", "b"]);
    for i in 0..100 {
        register(&workbench, &format!("i{i}"), cx);
    }
    assert_eq!(cached(&workbench, cx), (50..100).rev().map(|i| format!("i{i}")).collect::<Vec<_>>(), "limits the cache");
}

/// labelService.ts: a window starts with the profile's cached formatters, so a reopened remote window names its host
/// before (or without) the resolver registering its formatter again.
#[gpui::test]
fn a_reopened_remote_window_names_its_host_from_the_cached_formatter(cx: &mut TestAppContext) {
    let (first, cx, _host) = remote_workbench(Some("ssh-remote+test"), cx);
    let formatter = json!({ "scheme": "vscode-remote", "authority": "ssh-remote+test", "formatting": { "label": "${path}", "separator": "/", "workspaceSuffix": "SSH: cached" } });
    first.update(cx, |workbench, cx| drop(workbench.register_label_formatter(&[json!(1), formatter], cx)));
    let storage = first.read_with(cx, |workbench, _| workbench.profile_storage.clone());

    let (reopened, cx, _host) = remote_workbench(Some("ssh-remote+test"), &mut cx.cx);
    reopened.update(cx, |workbench, _| {
        workbench.restore_profile_state(storage.clone(), storage);
        workbench.remote.state = ConnectionState::Disconnected;
    });
    assert_eq!(status_text(&reopened, cx).unwrap().0, "$(alert) Disconnected from SSH: cached");
}

/// remote.ts `VIEW_CONTAINER`: a resolver's `contributes.views.remote` (contribViewsRemote) shows in the Remote
/// Explorer, which `workbench.view.remote` opens and draws; without a remote view the activity bar leaves it out
/// (`hideIfEmpty`). The proposal is product.json's for open-remote-ssh.
#[test]
fn remote_explorer_holds_the_remote_views() {
    with_drawn_text(|cx, drawn| {
        let (dir, resolver) = resolver_extension("explorer", json!({ "remote": [{ "id": "sshHosts", "name": "SSH Targets", "group": "targets@1" }] }));
        let (workbench, cx, _host) = remote_workbench(Some("ssh-remote+test"), cx);
        top_activity_bar(&workbench, &dir, cx);
        workbench.update(cx, |workbench, cx| workbench.set_tree_views(&[], cx));
        draw(cx);
        assert!(cx.debug_bounds("workbench.view.explorer").is_some(), "the activity bar draws");
        assert!(cx.debug_bounds(REMOTE_EXPLORER).is_none(), "no remote view, no Remote Explorer item");

        workbench.update(cx, |workbench, cx| workbench.set_tree_views(std::slice::from_ref(&resolver), cx));
        draw(cx);
        assert!(cx.debug_bounds(REMOTE_EXPLORER).is_some(), "a remote view brings the Remote Explorer item");
        drawn.take_contains("");
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.view.remote", Vec::new(), window, cx)));
        draw(cx);
        let lines = drawn.lines.lock().unwrap().clone();
        assert!(lines.iter().any(|line| line == "Remote Explorer: SSH Targets"), "the side bar draws the Remote Explorer with its view: {lines:?}");
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// remote.ts registers `VIEW_CONTAINER` whatever extensions run: a profile switch that takes the resolver away while
/// the Remote Explorer shows leaves it registered and drawn, empty and out of the activity bar.
#[test]
fn the_shown_remote_explorer_stays_when_its_views_go() {
    with_drawn_text(|cx, drawn| {
        let (dir, resolver) = resolver_extension("explorer-gone", json!({ "remote": [{ "id": "sshHosts", "name": "SSH Targets" }] }));
        let (workbench, cx, _host) = remote_workbench(Some("ssh-remote+test"), cx);
        top_activity_bar(&workbench, &dir, cx);
        workbench.update(cx, |workbench, cx| workbench.set_running_extensions(vec![resolver], cx));
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.view.remote", Vec::new(), window, cx)));
        draw(cx);
        assert!(cx.debug_bounds(REMOTE_EXPLORER).is_some());
        assert!(drawn.take_contains("Remote Explorer: SSH Targets"), "the side bar title names the Remote Explorer's one view");
        // user_data_profile.rs `update_current_profile` -> `start_extension_hosts`: the new profile runs no resolver.
        workbench.update(cx, |workbench, cx| workbench.set_running_extensions(Vec::new(), cx));
        draw(cx);
        let lines = drawn.lines.lock().unwrap().clone();
        assert!(lines.iter().any(|line| line == "Remote Explorer"), "the side bar still draws the Remote Explorer, its title without the view that went: {lines:?}");
        assert!(cx.debug_bounds("workbench.view.explorer").is_some(), "the activity bar draws");
        assert!(cx.debug_bounds(REMOTE_EXPLORER).is_none(), "the empty Remote Explorer leaves the activity bar");
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// remote.ts `VIEW_CONTAINER` `nls.localize2('remote.explorer')` and viewsService.ts `registerOpenViewContainerAction`
/// (`localize('show view', "Show {0}")`, `Categories.View`): the Remote Explorer in the display language.
#[test]
fn remote_explorer_is_localized() {
    with_drawn_text(|cx, drawn| {
        let _pack = crate::nls::test_pack::set(json!({
            "vs/workbench/contrib/remote/browser/remote": { "remote.explorer": "Remote-Explorer" },
            "vs/workbench/services/views/browser/viewsService": { "show view": "{0} anzeigen" },
            "vs/platform/action/common/actionCommonCategories": { "view": "Ansicht" },
        }));
        let (dir, resolver) = resolver_extension("explorer-nls", json!({ "remote": [{ "id": "sshHosts", "name": "SSH Targets" }] }));
        let (workbench, cx, _host) = remote_workbench(Some("ssh-remote+test"), cx);
        workbench.update(cx, |workbench, cx| workbench.set_tree_views(std::slice::from_ref(&resolver), cx));
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.view.remote", Vec::new(), window, cx)));
        draw(cx);
        let lines = drawn.lines.lock().unwrap().clone();
        assert!(lines.iter().any(|line| line == "Remote-Explorer: SSH Targets"), "the side bar title draws the localized container: {lines:?}");
        drawn.take_contains("");
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.action.showCommands", Vec::new(), window, cx)));
        cx.simulate_input("remote explorer");
        draw(cx);
        let lines = drawn.lines.lock().unwrap().clone();
        assert!(lines.iter().any(|line| line == "Ansicht: Remote-Explorer anzeigen"), "the palette draws the localized command in its localized category: {lines:?}");
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// mainThreadLabelService.ts goes with its extension host: a stopped host's formatters no longer name the host,
/// the next host's do, and the profile's cache keeps them.
#[gpui::test]
fn a_stopped_hosts_label_formatters_go_with_it(cx: &mut TestAppContext) {
    let (workbench, cx, _host) = remote_workbench(Some("ssh-remote+test"), cx);
    let formatter = |suffix: &str| json!({ "scheme": "vscode-remote", "authority": "ssh-remote+test", "formatting": { "label": "${path}", "separator": "/", "workspaceSuffix": suffix } });
    workbench.update(cx, |workbench, cx| {
        workbench.remote.state = ConnectionState::Disconnected;
        drop(workbench.register_label_formatter(&[json!(1), formatter("SSH: old host")], cx));
        workbench.stop_extension_host(cx).detach();
    });
    assert_eq!(status_text(&workbench, cx).unwrap().0, "$(alert) Disconnected from ssh-remote+test");
    workbench.update(cx, |workbench, cx| drop(workbench.register_label_formatter(&[json!(1), formatter("SSH: new host")], cx)));
    assert_eq!(status_text(&workbench, cx).unwrap().0, "$(alert) Disconnected from SSH: new host");
    workbench.update(cx, |workbench, cx| drop(workbench.unregister_label_formatter(&[json!(1)], cx)));
    assert_eq!(status_text(&workbench, cx).unwrap().0, "$(alert) Disconnected from ssh-remote+test");
    let cached = workbench.read_with(cx, |workbench, _| workbench.profile_storage.lock().unwrap().get(super::FORMATTER_CACHE_KEY).map(str::to_owned)).unwrap();
    assert_eq!(cached, r#"{"formatters":[{"scheme":"vscode-remote","authority":"ssh-remote+test","formatting":{"label":"${path}","separator":"/","workspaceSuffix":"SSH: new host"},"priority":true}]}"#);
}

/// abstractExtensionService.ts `_onExtensionHostCrashOrExit` -> `_doStopExtensionHosts`: the current host's exit
/// takes its MainThreadLabelService formatters with it, as a stop does; a host a restart replaced does not count.
#[gpui::test]
fn an_exited_hosts_label_formatters_go_with_it(cx: &mut TestAppContext) {
    let (workbench, cx, _host) = remote_workbench(Some("ssh-remote+test"), cx);
    let formatter = json!({ "scheme": "vscode-remote", "authority": "ssh-remote+test", "formatting": { "label": "${path}", "separator": "/", "workspaceSuffix": "SSH: test" } });
    let start = workbench.update(cx, |workbench, cx| {
        workbench.remote.state = ConnectionState::Disconnected;
        drop(workbench.register_label_formatter(&[json!(1), formatter], cx));
        workbench.extension_host_started(cx)
    });
    workbench.update_in(cx, |workbench, window, cx| workbench.extension_host_exited(start - 1, window, cx));
    assert_eq!(status_text(&workbench, cx).unwrap().0, "$(alert) Disconnected from SSH: test");
    workbench.update_in(cx, |workbench, window, cx| workbench.extension_host_exited(start, window, cx));
    assert_eq!(status_text(&workbench, cx).unwrap().0, "$(alert) Disconnected from ssh-remote+test");
}

/// windowsStateHandler.ts `doGetNewWindowState` reads the invoking window: `vscode.newWindow` opens the new window
/// only after the invoking window's update, when that window can be read again.
#[gpui::test]
fn a_new_remote_window_opens_after_the_invoking_windows_update(cx: &mut TestAppContext) {
    let (workbench, cx, _host) = remote_workbench(None, cx);
    let during = workbench.update_in(cx, |workbench, window, cx| {
        let before = cx.windows().len();
        drop(workbench.execute_command("vscode.newWindow", vec![json!({ "remoteAuthority": "ssh-remote+b" })], window, cx));
        cx.windows().len() - before
    });
    assert_eq!(during, 0, "nothing opened inside the invoking window's update");
    cx.run_until_parked();
    assert_eq!(window_authorities(cx), [None, Some("ssh-remote+b".to_owned())]);
}

/// nativeHostService.ts `doOpenWindow`: a folder that is neither `file` nor `vscode-remote` opens on this window's
/// remote authority, and local with `forceLocalWindow` (workspaceCommands.ts `remoteAuthority: null`).
#[gpui::test]
fn a_virtual_folder_opens_on_this_windows_authority_unless_forced_local(cx: &mut TestAppContext) {
    let (workbench, cx, _host) = remote_workbench(Some("ssh-remote+test"), cx);
    let test = || Some("ssh-remote+test".to_owned());
    let memfs = json!({ "scheme": "memfs", "authority": "", "path": "/rscode-remote-virtual" });
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("vscode.openFolder", vec![memfs.clone(), json!({ "forceNewWindow": true })], window, cx)));
    cx.run_until_parked();
    assert_eq!(window_authorities(cx), [test(), test()]);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("vscode.openFolder", vec![memfs, json!({ "forceNewWindow": true, "forceLocalWindow": true })], window, cx)));
    cx.run_until_parked();
    assert_eq!(window_authorities(cx), [None, test(), test()]);
}

/// The remote authority of every open window, sorted; `None` for a local one.
fn window_authorities(cx: &mut VisualTestContext) -> Vec<Option<String>> {
    windows_by(cx, |workbench| workbench.remote.authority.clone())
}

/// workspaceActions.ts `CloseWorkspaceAction` keeps the window's remote authority; remoteIndicator.ts Close Remote
/// Connection of a local virtual workspace (`virtualWorkspace` shows it) opens an empty local window.
#[gpui::test]
fn closing_a_folder_keeps_the_windows_authority(cx: &mut TestAppContext) {
    let (workbench, cx, _host) = remote_workbench(Some("ssh-remote+test"), cx);
    let test = || Some("ssh-remote+test".to_owned());
    let memfs = json!({ "scheme": "memfs", "authority": "", "path": "/rscode-remote-close-folder" });
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("vscode.openFolder", vec![memfs.clone(), json!({ "forceReuseWindow": true })], window, cx)));
    cx.run_until_parked();
    let remote = window_of(test().as_deref(), cx);
    assert!(remote.read_with(cx, |workbench, _| workbench.workspace().is_some()).unwrap(), "the folder opens");
    drop(remote.update(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.action.closeFolder", Vec::new(), window, cx))));
    cx.run_until_parked();
    assert_eq!(window_authorities(cx), [test()]);
    assert!(window_of(test().as_deref(), cx).read_with(cx, |workbench, _| workbench.workspace().is_none()).unwrap());

    drop(window_of(test().as_deref(), cx).update(cx, |workbench, window, cx| drop(workbench.execute_command("vscode.openFolder", vec![memfs, json!({ "forceReuseWindow": true, "forceLocalWindow": true })], window, cx))));
    cx.run_until_parked();
    let local = window_of(None, cx);
    assert!(local.read_with(cx, |workbench, _| workbench.workspace().is_some()).unwrap(), "a local virtual workspace");
    drop(local.update(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.action.remote.close", Vec::new(), window, cx))));
    cx.run_until_parked();
    assert_eq!(window_authorities(cx), [None]);
    assert!(window_of(None, cx).read_with(cx, |workbench, _| workbench.workspace().is_none()).unwrap(), "closed into an empty window");
}

/// workspaceCommands.ts `vscode.newWindow` (nativeHostService.ts `doOpenEmptyWindow`: an omitted authority is this
/// window's, `null` a local window) and `vscode.openFolder` of a `vscode-remote` folder, then remoteIndicator.ts
/// Close Remote Connection.
#[gpui::test]
fn remote_window_commands_open_and_close_the_authoritys_window(cx: &mut TestAppContext) {
    let (workbench, cx, _host) = remote_workbench(Some("ssh-remote+test"), cx);
    let test = || Some("ssh-remote+test".to_owned());
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("vscode.newWindow", Vec::new(), window, cx)));
    cx.run_until_parked();
    assert_eq!(window_authorities(cx), [test(), test()]);
    workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("vscode.newWindow", vec![json!({ "remoteAuthority": null })], window, cx)));
    cx.run_until_parked();
    assert_eq!(window_authorities(cx), [None, test(), test()]);

    // A remote folder replaces the local window with its authority's, empty until it connects.
    let folder = json!({ "scheme": "vscode-remote", "authority": "ssh-remote+other", "path": "/home/test/proj" });
    let local = window_of(None, cx);
    drop(local.update(cx, |workbench, window, cx| drop(workbench.execute_command("vscode.openFolder", vec![folder, json!({ "forceReuseWindow": true, "forceProfile": "Work" })], window, cx))));
    cx.run_until_parked();
    let other = || Some("ssh-remote+other".to_owned());
    assert_eq!(window_authorities(cx), [other(), test(), test()]);
    let (folder, profile) = window_of(other().as_deref(), cx).read_with(cx, |workbench, _| (workbench.workspace_location(), workbench.cli_profile.name.clone())).unwrap();
    assert_eq!((folder, profile), (None, Some("Work".to_owned())), "empty until it connects, on the forced profile");

    drop(window_of(other().as_deref(), cx).update(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.action.remote.close", Vec::new(), window, cx))));
    cx.run_until_parked();
    assert_eq!(window_authorities(cx), [None, test(), test()]);
}

/// remoteIndicator.ts: `status.host` draws leftmost in a remote window, its alert icon and host label from the
/// formatter the resolver registers through mainThreadLabelService.ts.
#[test]
fn remote_indicator_draws_leftmost_with_the_registered_host_label() {
    with_drawn_text(|cx, drawn| {
        let (workbench, cx, _host) = remote_workbench(Some("ssh-remote+test"), cx);
        let formatter = json!({ "scheme": "vscode-remote", "authority": "ssh-remote+*", "formatting": { "label": "${path}", "separator": "/", "workspaceSuffix": "SSH: test" } });
        draw(cx);
        drawn.take_contains("");
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.remote.state = ConnectionState::Disconnected;
            workbench.answer_host_request("MainThreadLabelService", "$registerResourceLabelFormatter", &[json!(1), formatter], window, cx).unwrap();
        });
        draw(cx);
        assert!(drawn.take_contains("Disconnected from SSH: test"), "the host label is drawn");
        let host = cx.debug_bounds("status-bar-entry-status.host").expect("a remote window draws its indicator");
        let problems = cx.debug_bounds("status-bar-entry-status.problems").expect("the problems entry draws");
        assert!(host.origin.x < problems.origin.x, "the indicator is leftmost");
        let scale = cx.update(|window, _| window.scale_factor());
        let icons = cx.read_rendered_frame(|scene, _| scene.monochrome_sprites.iter().map(|sprite| sprite.bounds).chain(scene.polychrome_sprites.iter().map(|sprite| sprite.bounds)).filter(|bounds| host.contains(&gpui::point(gpui::px(bounds.origin.x.0 as f32 / scale), gpui::px(bounds.origin.y.0 as f32 / scale)))).count());
        assert_eq!(icons, 1, "`$(alert)` draws as an icon");
        // theme.ts `STATUS_BAR_ITEM_REMOTE_BACKGROUND`/`..._FOREGROUND` of a theme that leaves them out ("default"
        // unsets Dark Modern's): the badge colors, drawn as the entry's fill and its icon.
        let (background, foreground) = workbench.update(cx, |workbench, _| {
            workbench.theme.set_customizations(&json!({ "statusBarItem.remoteBackground": "default", "statusBarItem.remoteForeground": "default" }), &Value::Null);
            (workbench.theme.color("activityBarBadge.background").unwrap(), workbench.theme.color("activityBarBadge.foreground").unwrap())
        });
        draw(cx);
        let inside = |bounds: gpui::Bounds<gpui::ScaledPixels>| host.contains(&gpui::point(gpui::px(bounds.origin.x.0 / scale), gpui::px(bounds.origin.y.0 / scale)));
        assert!(cx.read_rendered_frame(|scene, _| scene.quads.iter().any(|quad| inside(quad.bounds) && quad.background == background.into())), "the indicator fills with the remote background");
        assert!(cx.read_rendered_frame(|scene, _| scene.monochrome_sprites.iter().any(|sprite| inside(sprite.bounds) && sprite.color == foreground.into())), "the icon draws in the remote foreground");
        // remoteIndicator.ts runs `showMenu` on a click, not ported: the click leaves the connection alone.
        cx.simulate_click(host.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(window_authorities(cx), [Some("ssh-remote+test".to_owned())]);
    });
}

/// viewsExtensionPoint.ts `addViews`: `canMoveView: viewContainer?.id !== REMOTE`, so a remote view neither drags
/// nor moves by command, and Move View does not list it.
#[test]
fn remote_views_cannot_move() {
    with_drawn_text(|cx, drawn| {
        let (dir, resolver) = resolver_extension("views-move", json!({ "remote": [{ "id": "sshHosts", "name": "SSH Targets" }], "explorer": [{ "id": "other", "name": "Other" }] }));
        let (workbench, cx, _host) = remote_workbench(Some("ssh-remote+test"), cx);
        workbench.update(cx, |workbench, cx| workbench.set_tree_views(std::slice::from_ref(&resolver), cx));
        draw(cx);
        drawn.take_contains("");
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.action.moveFocusedView", vec![json!("sshHosts")], window, cx)));
        draw(cx);
        assert!(cx.debug_bounds("quick-input-title").is_none() && cx.debug_bounds("quick-input-label").is_none(), "no destination pick for a remote view");
        workbench.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("workbench.action.moveView", vec![], window, cx)));
        draw(cx);
        let lines = drawn.lines.lock().unwrap().clone();
        assert!(cx.debug_bounds("quick-input-label").is_some(), "the Move View pick draws");
        assert!(lines.iter().any(|line| line == "Other"), "it lists the movable Explorer view: {lines:?}");
        assert!(!lines.iter().any(|line| line.contains("SSH Targets")), "it leaves the remote view out: {lines:?}");
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// viewPaneContainer.ts `onDrop` of a `composite`: `!allViews.some(v => !v.canMoveView)`, so the Remote Explorer's
/// activity item dropped on an Explorer pane merges nothing.
#[gpui::test]
fn the_remote_explorer_dropped_on_a_pane_does_not_merge(cx: &mut TestAppContext) {
    let (dir, resolver) = resolver_extension("container-drag", json!({ "remote": [{ "id": "sshHosts", "name": "SSH Targets" }], "explorer": [{ "id": "other", "name": "Other" }] }));
    let (workbench, cx, _host) = remote_workbench(Some("ssh-remote+test"), cx);
    workbench.update(cx, |workbench, cx| workbench.set_tree_views(std::slice::from_ref(&resolver), cx));
    // The top activity bar's tabs carry their container's id as a debug selector.
    top_activity_bar(&workbench, &dir, cx);
    cx.update(|window, cx| drop(window.draw(cx)));
    let item = cx.debug_bounds(REMOTE_EXPLORER).expect("the Remote Explorer's activity item").center();
    let pane = cx.debug_bounds("pane-header-other").expect("the Explorer's Other pane").center();
    cx.simulate_mouse_down(item, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.simulate_mouse_move(item + gpui::point(gpui::px(10.), gpui::px(0.)), gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.simulate_mouse_move(pane, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.simulate_mouse_up(pane, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.run_until_parked();
    let container = workbench.read_with(cx, |workbench, _| workbench.view_container(&workbench.movable_view("sshHosts").unwrap()));
    assert_eq!(container, REMOTE_EXPLORER);
    let _ = std::fs::remove_dir_all(&dir);
}

/// strings.ts `truncate` cuts at `value.length`, in UTF-16 code units: an astral character counts twice.
#[test]
fn truncate_counts_utf16_units() {
    assert_eq!(truncate("😀😀x", 2), "😀…");
    assert_eq!(truncate("abc", 3), "abc");
    assert_eq!(truncate("abcd", 3), "abc…");
}

/// terminalProfiles.ts `ITerminalProfile` of the server: its name, path, arguments (a string on Windows),
/// environment with unset variables, icon and flags.
#[test]
fn the_servers_terminal_profiles_become_the_windows() {
    let profile = remote_profile(&json!({ "profileName": "bash", "path": "/usr/bin/bash", "args": ["-l"], "env": { "A": "1", "B": null }, "icon": { "id": "terminal-bash" }, "isAutoDetected": true, "isDefault": true })).unwrap();
    assert_eq!((profile.name.as_str(), profile.path.to_str().unwrap(), profile.args.as_slice()), ("bash", "/usr/bin/bash", ["-l".to_owned()].as_slice()));
    assert_eq!((profile.env.get("A"), profile.env.get("B")), (Some(&Some("1".to_owned())), Some(&None)));
    assert_eq!(profile.icon.as_deref(), Some("terminal-bash"));
    assert!(profile.auto_detected && !profile.override_name);
    assert_eq!(remote_profile(&json!({ "profileName": "cmd", "path": "C:\\cmd.exe", "args": "/k" })).unwrap().args, ["/k"]);
    assert!(remote_profile(&json!({ "path": "/bin/sh" })).is_none());
}

/// searchService.ts `searchWithProviders` from a search editor: its remote folder is the remote host's text search
/// (`$provideTextSearchResults` over the folder's `vscode-remote` uri), whose matches fill the editor.
#[gpui::test]
fn a_search_editor_searches_the_remote_folders_through_the_remote_host(cx: &mut TestAppContext) {
    let folder = config::uri::Uri::parse("vscode-remote://ssh-remote+h/home/a/p").unwrap();
    let (workbench, cx, host) = remote_workbench_on(Some("ssh-remote+h"), Some(config::workspace::Workspace::folder_uri(folder)), cx);
    workbench.update(cx, |workbench, _| drop(workbench.handle_search_request("$registerTextSearchProvider", &[json!(7), json!("vscode-remote")])));
    workbench.update_in(cx, |workbench, window, cx| workbench.execute_command("search.action.openNewEditor", vec![json!({ "query": "needle", "contextLines": 0, "triggerSearch": true })], window, cx));
    cx.run_until_parked();
    let request = host.try_iter().find(|message| message.method == "$provideTextSearchResults").expect("the remote host searches");
    assert_eq!(request.args[0], json!(7));
    assert_eq!(request.args[2]["folderQueries"][0]["folder"], json!({ "$mid": 1, "scheme": "vscode-remote", "authority": "ssh-remote+h", "path": "/home/a/p" }));
    assert_eq!(request.args[2]["contentPattern"]["pattern"], json!("needle"));
    let session = request.args[1].clone();
    let range = |start: u64, end: u64| json!({ "startLineNumber": 0, "startColumn": start, "endLineNumber": 0, "endColumn": end });
    let found = json!({ "resource": { "scheme": "vscode-remote", "authority": "ssh-remote+h", "path": "/home/a/p/src/x.rs" }, "results": [{ "previewText": "let needle = 1;", "rangeLocations": [{ "preview": range(4, 10), "source": range(4, 10) }] }] });
    workbench.update(cx, |workbench, _| drop(workbench.handle_search_request("$handleTextMatch", &[json!(7), session, json!([found])])));
    request.reply.unwrap().send(Ok(json!({ "limitHit": false }))).unwrap();
    cx.run_until_parked();
    cx.executor().advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    let text = workbench.read_with(cx, |workbench, _| workbench.editors.active().unwrap().document().lines.join("\n"));
    assert!(text.starts_with("1 result - 1 file"), "{text}");
    assert!(text.contains("x.rs:") && text.contains("  1: let needle = 1;"), "{text}");
}

/// The server's machine settings file as `allow_unsigned_extensions` sees it: what a read answers, and what was written.
/// A read that `hangs` answers only once it is cancelled.
struct MachineSettings {
    read: files::Result<Vec<u8>>,
    next_read: Option<files::Result<Vec<u8>>>,
    written: Option<(Vec<u8>, bool, bool)>,
    hangs: bool,
}

impl files::FileSystem for MachineSettings {
    fn capabilities(&mut self, _: &str) -> Option<u32> {
        Some(0)
    }
    fn stat(&mut self, _: &files::Resource) -> files::Result<files::Stat> {
        Err(files::plain_error("not used"))
    }
    fn read_dir(&mut self, _: &files::Resource) -> files::Result<Vec<(String, u32)>> {
        Err(files::plain_error("not used"))
    }
    fn read_file(&mut self, _: &files::Resource, cancelled: &dyn Fn() -> bool) -> files::Result<Vec<u8>> {
        while self.hangs && !cancelled() {}
        match self.hangs {
            true => Err(files::plain_error("Canceled")),
            false => {
                let result = self.read.clone();
                if let Some(next) = self.next_read.take() {
                    self.read = next;
                }
                result
            }
        }
    }
    fn write_file(&mut self, _: &files::Resource, content: &[u8], create: bool, overwrite: bool) -> files::Result<()> {
        self.written = Some((content.to_vec(), create, overwrite));
        Ok(())
    }
    fn mkdir(&mut self, _: &files::Resource) -> files::Result<()> {
        Ok(())
    }
    fn delete(&mut self, _: &files::Resource, _: bool, _: bool) -> files::Result<()> {
        Err(files::plain_error("not used"))
    }
    fn rename(&mut self, _: &files::Resource, _: &files::Resource, _: bool) -> files::Result<()> {
        Err(files::plain_error("not used"))
    }
    fn copy(&mut self, _: &files::Resource, _: &files::Resource, _: bool) -> files::Result<()> {
        Err(files::plain_error("not used"))
    }
}

/// A machine settings file that could not be read is not written over with only `extensions.verifySignature`; a missing
/// one is created with it, and one that has other settings keeps them.
#[test]
fn the_servers_machine_settings_are_written_only_when_read() {
    let settings = files::Resource { scheme: "vscode-remote".into(), authority: "ssh-remote+h".into(), path: "/home/a/.rscode-server/data/Machine/settings.json".into(), query: String::new() };
    let written = |read: files::Result<Vec<u8>>, next_read| {
        let mut fs = MachineSettings { read, next_read, written: None, hangs: false };
        let result = super::allow_unsigned_extensions(&mut fs, &settings);
        (result, fs.written)
    };
    for read in [
        Err(files::provider_error(files::UNAVAILABLE, "Connection closed")),
        Ok(b"{ \"a\": \"\xff\" }".to_vec()),
        Ok(b"{ invalid json".to_vec()),
    ] {
        let (result, written) = written(read, None);
        assert!(result.is_err());
        assert_eq!(written, None);
    }
    let (result, missing) = written(Err(files::provider_error(files::FILE_NOT_FOUND, "missing")), None);
    assert!(result.is_ok());
    assert!(matches!(missing, Some((bytes, true, false)) if serde_json::from_slice::<Value>(&bytes).is_ok_and(|value| value == json!({ "extensions.verifySignature": false }))));
    let (result, existing) = written(Ok(br#"{ "a.b": 1 }"#.to_vec()), None);
    assert!(result.is_ok());
    assert!(matches!(existing, Some((bytes, false, true)) if serde_json::from_slice::<Value>(&bytes).is_ok_and(|value| value == json!({ "a.b": 1, "extensions.verifySignature": false }))));

    let (result, changed) = written(Ok(br#"{ "a.b": 1 }"#.to_vec()), Some(Ok(br#"{ "a.b": 2 }"#.to_vec())));
    assert!(result.is_err());
    assert_eq!(changed, None);

    for content in [br#"{ "extensions.verifySignature": true }"#.as_slice(), br#"{ "extensions": { "verifySignature": true } }"#.as_slice()] {
        let (result, written) = written(Ok(content.to_vec()), None);
        assert!(result.is_ok());
        assert_eq!(written, None);
    }

    let (result, commented) = written(Ok(b"{\n  // Keep this comment\n  \"a.b\": 1,\n}".to_vec()), None);
    assert!(result.is_ok());
    assert!(matches!(commented, Some((bytes, false, true)) if std::str::from_utf8(&bytes).is_ok_and(|text| {
        let mut errors = Vec::new();
        let value = config::json::parse(text, &mut errors, Default::default());
        errors.is_empty() && value == Some(json!({ "a.b": 1, "extensions.verifySignature": false })) && text.contains("// Keep this comment")
    })));
}

fn machine_settings_resource() -> files::Resource {
    files::Resource { scheme: "vscode-remote".into(), authority: "ssh-remote+h".into(), path: "/home/a/.rscode-server/data/Machine/settings.json".into(), query: String::new() }
}

/// configuration.ts `FileServiceBasedRemoteUserConfiguration.reload`: a missing file is empty; a read that fails, or
/// that is still running when the deadline passes, is an error the connection goes on without.
#[test]
fn the_servers_machine_settings_are_read_within_a_deadline() {
    let read = |read: files::Result<Vec<u8>>, hangs: bool| {
        let calls = std::cell::Cell::new(0);
        let expired = || {
            calls.set(calls.get() + 1);
            calls.get() > 3
        };
        let result = super::read_machine_settings(&mut MachineSettings { read, next_read: None, written: None, hangs }, &machine_settings_resource(), &expired);
        (result, calls.get())
    };
    assert_eq!(read(Err(files::provider_error(files::FILE_NOT_FOUND, "missing")), false).0, Ok(None));
    assert_eq!(read(Ok(br#"{ "a.b": 1 }"#.to_vec()), false).0, Ok(Some(r#"{ "a.b": 1 }"#.to_owned())));
    assert!(read(Err(files::provider_error(files::UNAVAILABLE, "Connection closed")), false).0.is_err());
    let (result, calls) = read(Ok(Vec::new()), true);
    assert!(result.is_err() && calls >= 4, "the read ends when the deadline passes");
}

/// A server extension's machine setting: registered before the server's settings apply, so the client's value is
/// dropped and the server's read, and the change reaches the window's host and a connected window's local host.
#[gpui::test]
fn the_servers_settings_apply_with_its_extensions_registry(cx: &mut TestAppContext) {
    const KEY: &str = "remoteTest.machineSetting";
    let (workbench, cx, host) = remote_workbench(Some("ssh-remote+test"), cx);
    let (sender, local_host) = std::sync::mpsc::channel();
    let extension = json!({
        "identifier": { "value": "test.remote" }, "name": "remote", "publisher": "test", "version": "1.0.0", "engines": { "vscode": "*" },
        "main": "./extension.js", "extensionKind": ["workspace"], "extensionLocation": { "scheme": "vscode-remote", "authority": "ssh-remote+test", "path": "/srv/ext/test.remote" },
        "contributes": { "configuration": { "properties": { KEY: { "type": "string", "default": "default", "scope": "machine" } } } },
    });
    workbench.update(cx, |workbench, cx| {
        let user_home = workbench.settings.lock().unwrap().user_home().to_path_buf();
        std::fs::write(user_home.join("settings.json"), json!({ KEY: "client" }).to_string()).unwrap();
        workbench.settings.lock().unwrap().set_remote();
        assert_eq!(workbench.setting(KEY), json!("client"), "an unregistered setting is read from the client");
        workbench.remote.local_host = Some(HostSync::new(sender));
        host.try_iter().for_each(drop);
        workbench.apply_remote_settings(&[extension], &Ok(Some(json!({ KEY: "server" }).to_string())), cx);
        assert_eq!(workbench.setting(KEY), json!("server"));
        let inspected = workbench.settings.lock().unwrap().configuration.inspect(KEY, &config::configuration::Overrides::default());
        assert_eq!(inspected.user_local.value, None, "the client's machine value is dropped once the server's extension registers it");
        workbench.apply_remote_settings(&[], &Ok(None), cx);
    });
    let changed = |messages: &std::sync::mpsc::Receiver<HostMessage>| messages.try_iter().filter(|message| message.method == "$acceptConfigurationChanged").map(|message| message.args[1]["keys"].clone()).collect::<Vec<_>>();
    for (name, messages) in [("host", &host), ("local host", &local_host)] {
        let keys = changed(messages);
        assert!(keys.first().is_some_and(|keys| keys.as_array().unwrap().contains(&json!(KEY))), "{name}: {keys:?}");
    }
}

/// A setting written by the resolver's host is also sent to the remote host after the request is answered.
#[gpui::test]
fn a_local_host_configuration_write_notifies_both_hosts(cx: &mut TestAppContext) {
    let (workbench, cx, remote) = remote_workbench(Some("ssh-remote+test"), cx);
    let (sender, local) = std::sync::mpsc::channel();
    workbench.update(cx, |workbench, _| {
        workbench.settings.lock().unwrap().set_remote();
        workbench.remote.local_host = Some(HostSync::new(sender));
        workbench.remote.local_host_start = Some(1);
        workbench.extension_host_starts = 2;
    });
    let request = exthost::session::ForwardedRequest {
        req: 1,
        proxy: "workbench",
        method: "updateConfiguration".into(),
        args: vec![json!({ "target": config::service::Target::UserLocal as u64, "key": "editor.tabSize", "value": 7 })],
    };
    let outcome = workbench.update_in(cx, |workbench, window, cx| workbench.handle_host_request_of(1, request, window, cx));
    assert!(matches!(outcome, crate::commands::Outcome::Ready(Ok(_))));
    for host in [&remote, &local] {
        assert!(host.try_iter().any(|message| message.method == "$acceptConfigurationChanged" && message.args[0]["userLocal"]["contents"]["editor"]["tabSize"] == 7));
    }
}

#[gpui::test]
fn a_machine_settings_read_error_is_shown_and_the_layer_is_empty(cx: &mut TestAppContext) {
    let (workbench, cx, _host) = remote_workbench(Some("ssh-remote+test"), cx);
    workbench.update(cx, |workbench, cx| {
        workbench.settings.lock().unwrap().set_remote();
        workbench.apply_remote_settings(&[], &Ok(Some(json!({ "editor.tabSize": 7 }).to_string())), cx);
        workbench.apply_remote_settings(&[], &Err("Canceled".to_owned()), cx);
        assert_eq!(workbench.setting("editor.tabSize"), json!(4));
    });
    assert!(notifications(&workbench, cx).iter().any(|message| message.contains("Canceled")), "{:?}", notifications(&workbench, cx));
}
