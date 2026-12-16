//! The forwarded ports of a remote window (P5 of port/notes.md "Remote (proposal)"): mainThreadTunnelService.ts for the
//! remote host (`$onFoundNewCandidates`, `$openTunnel`, `$closeTunnel`, `$getTunnels`), the auto-forwarding of
//! remoteExplorer's `AutomaticPortForwarding` (`remote.autoForwardPorts`, notify on forward), the Forward a Port and Stop
//! Forwarding Port commands of tunnelView.ts, and the `remote.forwardedPorts` status entry. The Ports view is a quick
//! pick of the forwarded ports here (shortcut: no tree view).

use std::collections::HashSet;

use gpui::{Context, Window};
use serde_json::{Value, json};

use super::Workbench;
use crate::commands::Outcome;
use crate::main_thread_status_bar::StatusEntry;
use crate::notifications::{Action, Notification, Run, Severity};

const FORWARD_COMMAND: &str = "remote.tunnel.forwardCommandPalette";
const CLOSE_COMMAND: &str = "remote.tunnel.closeCommandPalette";
const SHOW_PORTS_COMMAND: &str = "~remote.forwardedPorts.focus";

/// `TunnelDto` of a forwarded port.
fn tunnel_dto(tunnel: &remote::tunnel::Tunnel) -> Value {
    json!({ "remoteAddress": { "host": tunnel.remote_host, "port": tunnel.remote_port }, "localAddress": format!("localhost:{}", tunnel.local_port), "public": false, "privacy": "private", "protocol": "http" })
}

impl Workbench {
    fn port_forwarder(&self) -> Option<std::sync::Arc<remote::tunnel::PortForwarder>> {
        self.remote.ports_slot.lock().unwrap().clone()
    }

    pub(super) fn register_remote_port_commands(&mut self) {
        self.commands.register(FORWARD_COMMAND, |workbench, args, window, cx| workbench.forward_port_command(args.first().cloned(), window, cx));
        self.commands.register(CLOSE_COMMAND, |workbench, _, window, cx| workbench.pick_forwarded_port(true, window, cx));
        self.commands.register(SHOW_PORTS_COMMAND, |workbench, _, window, cx| workbench.pick_forwarded_port(false, window, cx));
    }

    /// mainThreadTunnelService.ts.
    pub(crate) fn handle_tunnel_request(&mut self, method: &str, args: &[Value], cx: &mut Context<Self>) -> Outcome {
        let arg = |index: usize| args.get(index).cloned().unwrap_or(Value::Null);
        match method {
            "$openTunnel" => {
                let options = arg(0);
                let Some(forwarder) = self.port_forwarder() else { return Outcome::Ready(Ok(Value::Null)) };
                let host = options["remoteAddress"]["host"].as_str().unwrap_or("localhost").to_owned();
                let Some(port) = options["remoteAddress"]["port"].as_u64().and_then(|port| u16::try_from(port).ok()) else { return Outcome::Ready(Ok(Value::Null)) };
                let local = options["localAddressPort"].as_u64().and_then(|port| u16::try_from(port).ok());
                let result = forwarder.forward(&host, port, local).map(|tunnel| tunnel_dto(&tunnel)).map_err(|error| json!({ "message": error.to_string() }));
                cx.notify();
                Outcome::Ready(result)
            }
            "$closeTunnel" => {
                let remote = arg(0);
                if let (Some(forwarder), Some(port)) = (self.port_forwarder(), remote["port"].as_u64()) {
                    forwarder.close(remote["host"].as_str().unwrap_or_default(), port as u16);
                    cx.notify();
                }
                Outcome::done()
            }
            "$getTunnels" => Outcome::Ready(Ok(Value::Array(self.port_forwarder().map(|forwarder| forwarder.tunnels().iter().map(tunnel_dto).collect()).unwrap_or_default()))),
            "$hasTunnelProvider" => Outcome::Ready(Ok(json!(false))),
            "$onFoundNewCandidates" => {
                self.ports_found(&arg(0), cx);
                Outcome::done()
            }
            _ => Outcome::done(),
        }
    }

    /// remoteExplorer.ts `OnAutoForwardedAction` over `ProcAutomaticPortForwarding`: the ports a process starts to listen
    /// on after the connection are forwarded, with a notification; those that listened before it are left to the user.
    fn ports_found(&mut self, candidates: &Value, cx: &mut Context<Self>) {
        let ports: Vec<(String, u16, String)> = candidates.as_array().into_iter().flatten().filter_map(|candidate| {
            let port = candidate["port"].as_u64().and_then(|port| u16::try_from(port).ok())?;
            Some((candidate["host"].as_str().unwrap_or("localhost").to_owned(), port, candidate["detail"].as_str().unwrap_or_default().to_owned()))
        }).collect();
        let Some(initial) = &mut self.remote.initial_candidates else {
            self.remote.initial_candidates = Some(ports.iter().map(|(_, port, _)| *port).collect::<HashSet<u16>>());
            return;
        };
        let new: Vec<(String, u16, String)> = ports.into_iter().filter(|(_, port, _)| !initial.contains(port)).collect();
        initial.extend(new.iter().map(|(_, port, _)| *port));
        if self.setting("remote.autoForwardPorts") == false {
            return;
        }
        let Some(forwarder) = self.port_forwarder() else { return };
        let tunnels = forwarder.tunnels();
        let already: HashSet<u16> = tunnels.iter().map(|tunnel| tunnel.remote_port).collect();
        // `forwardCandidates`: a port without its process, or one of this app's own local ports (a remote that is this
        // machine sees them), is not forwarded.
        for (host, port, detail) in new.into_iter().filter(|(host, port, detail)| !detail.is_empty() && !already.contains(port) && !is_tunnel_local_endpoint(host, *port, &tunnels) && !is_local_extension_host(detail)) {
            let host = if host == "0.0.0.0" || host == "::" || host.is_empty() { "localhost".to_owned() } else { host };
            match forwarder.forward(&host, port, None) {
                Ok(tunnel) => self.notify_forwarded(&tunnel, &detail),
                Err(error) => self.notify_error(format!("Unable to forward {host}:{port}. {error}")),
            }
        }
        cx.notify();
    }

    /// remoteExplorer.ts `OnAutoForwardedAction.notify`.
    fn notify_forwarded(&mut self, tunnel: &remote::tunnel::Tunnel, detail: &str) {
        let url = format!("http://localhost:{}", tunnel.local_port);
        let process = if detail.is_empty() { String::new() } else { format!(" ({detail})") };
        let message = format!("Your application{process} running on port {} is available. See all forwarded ports with \"Ports: Focus on Ports View\".", tunnel.remote_port);
        let mut notification = Notification::new(Severity::Info, message);
        notification.primary.push(Action { id: "remote.tunnel.openInBrowser".into(), label: "Open in Browser".into(), run: Run::Command("vscode.open".into(), vec![json!(url)]) });
        self.notify(notification);
    }

    /// tunnelView.ts `ForwardPortAction`: the port (or `host:port`) typed in, forwarded.
    fn forward_port_command(&mut self, arg: Option<Value>, window: &mut Window, cx: &mut Context<Self>) -> Outcome {
        use crate::quick_input::{Kind, QuickInput};
        if self.port_forwarder().is_none() {
            self.notify_error("Forwarding a port needs a remote connection.");
            return Outcome::done();
        }
        if let Some(value) = arg.as_ref().and_then(|value| value.as_u64().map(|port| port.to_string()).or_else(|| value.as_str().map(str::to_owned))) {
            self.forward_typed_port(&value, cx);
            return Outcome::done();
        }
        let mut input = QuickInput::new(0, Kind::InputBox);
        input.prompt = Some("Port number or address (eg. 3000 or 10.10.10.10:2000).".into());
        input.placeholder = Some("Port number or address".into());
        let (sender, receiver) = futures::channel::oneshot::channel();
        let id = self.quick_inputs.add(input, crate::main_thread_quick_open::Owner::Debug(Some(sender)));
        self.show_quick_input(id, window, cx);
        self.flush_quick_input_events(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Some(value)) = receiver.await else { return };
            let _ = this.update(cx, |workbench, cx| workbench.forward_typed_port(&value, cx));
        })
        .detach();
        Outcome::done()
    }

    fn forward_typed_port(&mut self, value: &str, cx: &mut Context<Self>) {
        let value = value.trim();
        let (host, port) = value.rsplit_once(':').map_or(("localhost", value), |(host, port)| (host, port));
        let Ok(port) = port.parse::<u16>() else {
            self.notify_error(format!("'{value}' is not a valid port or address."));
            return;
        };
        let Some(forwarder) = self.port_forwarder() else { return };
        match forwarder.forward(host, port, None) {
            Ok(tunnel) => self.notify_forwarded(&tunnel, ""),
            Err(error) => self.notify_error(format!("Unable to forward {host}:{port}. {error}")),
        }
        cx.notify();
    }

    /// The Ports view as a quick pick: a forwarded port opens in the browser, or stops (`close`).
    fn pick_forwarded_port(&mut self, close: bool, window: &mut Window, cx: &mut Context<Self>) -> Outcome {
        use crate::quick_input::{Entry, Item, Kind, QuickInput};
        let tunnels = self.port_forwarder().map(|forwarder| forwarder.tunnels()).unwrap_or_default();
        if tunnels.is_empty() {
            let mut notification = Notification::new(Severity::Info, "No ports are forwarded.");
            notification.primary.push(Action { id: "remote.tunnel.forward".into(), label: "Forward a Port".into(), run: Run::Command(FORWARD_COMMAND.into(), Vec::new()) });
            self.notify(notification);
            return Outcome::done();
        }
        let items: Vec<Entry> = tunnels.iter().enumerate().map(|(index, tunnel)| {
            let description = format!("localhost:{}", tunnel.local_port);
            Entry::Item(Item { handle: index as i64, label: format!("$(radio-tower) {}:{}", tunnel.remote_host, tunnel.remote_port), description: Some(description), ..Item::default() })
        }).collect();
        let mut input = QuickInput::new(0, Kind::QuickPick);
        input.placeholder = Some(if close { "Choose a port to stop forwarding".into() } else { "Forwarded ports: pick one to open it in the browser".into() });
        input.set_items(items);
        let picked = self.choose(input, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let Some(index) = picked.await.ok().and_then(Result::ok).and_then(|picked| picked.as_i64()) else { return };
            let Some(tunnel) = tunnels.get(index as usize).cloned() else { return };
            let _ = this.update_in(cx, |workbench, window, cx| {
                match close {
                    true => {
                        if let Some(forwarder) = workbench.port_forwarder() {
                            forwarder.close(&tunnel.remote_host, tunnel.remote_port);
                        }
                    }
                    false => drop(workbench.execute_command("vscode.open", vec![json!(format!("http://localhost:{}", tunnel.local_port))], window, cx)),
                }
                cx.notify();
            });
        })
        .detach();
        Outcome::done()
    }

    /// remoteExplorer's `remote.forwardedPorts` status entry: how many ports are forwarded.
    pub(super) fn remote_ports_status_entry(&self) -> Option<StatusEntry> {
        let tunnels = self.port_forwarder()?.tunnels();
        if tunnels.is_empty() {
            return None;
        }
        let tooltip = format!("Forwarded Ports: {}", tunnels.iter().map(|tunnel| tunnel.remote_port.to_string()).collect::<Vec<_>>().join(", "));
        Some(StatusEntry {
            entry_id: "status.forwardedPorts".into(),
            extension_id: None,
            id: "status.forwardedPorts".into(),
            name: "Forwarded Ports".into(),
            text: format!("$(radio-tower) {}", tunnels.len()),
            tooltip: Some(tooltip),
            command: Some(json!({ "id": SHOW_PORTS_COMMAND, "title": "" })),
            color: None,
            background_color: None,
            kind: None,
            align_left: true,
            priority: 40.0,
            secondary: 0,
            show_progress: false,
        })
    }
}

/// remoteExplorer.ts `isCandidateRemappedTunnelLocalEndpoint`: a candidate on the remote's loopback that is the local
/// port of a tunnel to another remote port is this window's own listener, seen by a remote on this same machine.
fn is_tunnel_local_endpoint(host: &str, port: u16, tunnels: &[remote::tunnel::Tunnel]) -> bool {
    // tunnel.ts `isLocalhost` and `isAllInterfaces`.
    let host = host.to_ascii_lowercase();
    let loopback = host == "localhost" || host == "::1" || host == "0:0:0:0:0:0:0:1" || host.strip_prefix("127.").is_some_and(|rest| rest.split('.').count() == 3 && rest.split('.').all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())));
    let all_interfaces = host == "0.0.0.0" || host == "::" || host == "0:0:0:0:0:0:0:0";
    (loopback || all_interfaces) && tunnels.iter().any(|tunnel| tunnel.local_port == port && tunnel.remote_port != port)
}

/// extHostTunnelService.ts `knownExcludeCmdline` leaves out VS Code's own processes (`_productName=VSCode`), which
/// RSCode's local extension host does not carry: its ports (an SSH resolver's tunnel) are left out here.
fn is_local_extension_host(detail: &str) -> bool {
    detail.contains("out-exthost/bootstrap-exthost.js")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_local_extension_hosts_ports_are_not_candidates() {
        assert!(is_local_extension_host("/opt/RSCode/bun --conditions=module-sync /opt/RSCode/resources/app/out-exthost/bootstrap-exthost.js --skipWorkspaceStorageLock"));
        assert!(!is_local_extension_host("python3 -m http.server 8765"));
    }

    fn tunnel(remote_port: u16, local_port: u16) -> remote::tunnel::Tunnel {
        remote::tunnel::Tunnel { remote_host: "localhost".into(), remote_port, local_port }
    }

    /// A remote on this machine sees the local port of each tunnel as a new port: forwarding it would forward its
    /// forward, on and on.
    #[test]
    fn the_local_port_of_a_tunnel_is_not_a_candidate() {
        let tunnels = [tunnel(8765, 41665)];
        assert!(is_tunnel_local_endpoint("127.0.0.1", 41665, &tunnels));
        assert!(is_tunnel_local_endpoint("0.0.0.0", 41665, &tunnels));
        assert!(is_tunnel_local_endpoint("localhost", 41665, &tunnels));
        assert!(!is_tunnel_local_endpoint("127.0.0.1", 8765, &tunnels), "the remote port itself");
        assert!(!is_tunnel_local_endpoint("192.168.1.2", 41665, &tunnels), "not on the remote's loopback");
        assert!(!is_tunnel_local_endpoint("127.0.0.1", 41666, &tunnels));
        assert!(!is_tunnel_local_endpoint("127.0.0.1", 8080, &[tunnel(8080, 8080)]), "a tunnel on the same port");
    }
}
