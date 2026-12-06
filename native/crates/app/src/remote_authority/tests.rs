use std::cell::RefCell;

use serde_json::json;

use super::*;

fn temporarily_not_available(message: &str) -> ResolverError {
    ResolverError { message: message.into(), code: ErrorCode::TemporarilyNotAvailable, handled: false }
}

fn resolved() -> ResolvedAuthority {
    ResolvedAuthority { authority: "test+remote".into(), connect_to: ConnectTo::WebSocket { host: "localhost".into(), port: 8080 }, connection_token: None }
}

/// extensionService.test.ts `MyTestExtensionService._resolveAuthority`: answers the queued results in order and counts
/// the attempts.
fn resolve_with(results: Vec<Result<ResolvedAuthority, ResolverError>>) -> (Result<ResolvedAuthority, ResolverError>, Vec<u32>) {
    let results = RefCell::new(results.into_iter());
    let attempts = RefCell::new(Vec::new());
    let result = futures::executor::block_on(resolve_initial(|attempt| {
        attempts.borrow_mut().push(attempt);
        let next = results.borrow_mut().next().unwrap_or_else(|| Err(ResolverError { message: "Method not implemented.".into(), code: ErrorCode::Unknown, handled: false }));
        async move { next }
    }));
    (result, attempts.into_inner())
}

/// extensionService.test.ts "Initial authority resolution retries temporary failures".
#[test]
fn remote_authority_initial_resolution_retries_temporary_failures() {
    let unknown = ResolverError { message: "test".into(), code: ErrorCode::Unknown, handled: false };
    let (result, attempts) = resolve_with(vec![Err(temporarily_not_available("test")), Err(unknown), Ok(resolved())]);
    assert_eq!((attempts, result), (vec![1, 2, 3], Ok(resolved())));
}

/// extensionService.test.ts "Initial authority resolution stops retrying after five failures".
#[test]
fn remote_authority_initial_resolution_stops_retrying_after_five_failures() {
    let (result, attempts) = resolve_with((1..=6).map(|attempt| Err(temporarily_not_available(&format!("attempt {attempt}")))).collect());
    assert_eq!((attempts.len(), result.unwrap_err().message), (5, "attempt 5".to_owned()));
}

/// extensionService.test.ts "Initial authority resolution does not retry when not available", and the same for no
/// resolver at all.
#[test]
fn remote_authority_initial_resolution_does_not_retry_when_not_available() {
    for code in [ErrorCode::NotAvailable, ErrorCode::NoResolverFound] {
        let (result, attempts) = resolve_with(vec![Err(ResolverError { message: "test".into(), code, handled: false }), Ok(resolved())]);
        assert_eq!((attempts, result.unwrap_err().code), (vec![1], code));
    }
}

/// extHostExtensionService.ts `$resolveAuthority`: a `ResolvedAuthority` the extension returned, its `connectTo` a
/// `WebSocketRemoteConnection` sent as JSON.
#[test]
fn remote_authority_result_dtos() {
    let ok = json!({ "type": "ok", "value": { "authority": { "authority": "ssh-remote+vsr-test", "connectTo": { "type": 0, "host": "127.0.0.1", "port": 40123 }, "connectionToken": "abc" }, "options": {}, "tunnelInformation": {} } });
    let resolved = parse_result(Ok(ok)).unwrap();
    assert_eq!(resolved, ResolvedAuthority { authority: "ssh-remote+vsr-test".into(), connect_to: ConnectTo::WebSocket { host: "127.0.0.1".into(), port: 40123 }, connection_token: Some("abc".into()) });
    assert_eq!(resolved.connect_to.to_string(), "WebSocket(127.0.0.1:40123)");
    let managed = json!({ "type": "ok", "value": { "authority": { "authority": "test+x", "connectTo": { "type": 1, "id": 2 } } } });
    assert_eq!(parse_result(Ok(managed)).unwrap().connect_to.to_string(), "Managed(2)");
    let error = json!({ "type": "error", "error": { "code": "NoResolverFound", "message": "No remote extension installed to resolve ssh-remote.", "detail": null } });
    assert_eq!(parse_result(Ok(error)), Err(ResolverError { message: "No remote extension installed to resolve ssh-remote.".into(), code: ErrorCode::NoResolverFound, handled: false }));
    let not_available = json!({ "type": "error", "error": { "code": "NotAvailable", "message": "Connection refused", "detail": true } });
    assert_eq!(parse_result(Ok(not_available)), Err(ResolverError { message: "Connection refused".into(), code: ErrorCode::NotAvailable, handled: true }));
    let unhandled = json!({ "type": "error", "error": { "code": "NotAvailable", "message": "Connection refused" } });
    assert!(!parse_result(Ok(unhandled)).unwrap_err().handled);
    for (name, code) in [("TemporarilyNotAvailable", ErrorCode::TemporarilyNotAvailable), ("InvalidAuthority", ErrorCode::InvalidAuthority), ("Other", ErrorCode::Unknown)] {
        let error = json!({ "type": "error", "error": { "code": name, "message": "m" } });
        assert_eq!(parse_result(Ok(error)).unwrap_err().code, code);
    }
    // extensionHostManager.ts: a call that threw in the host is an Unknown error with its message.
    let thrown = parse_result(Err(json!({ "$isError": true, "name": "Error", "message": "boom" })));
    assert_eq!(thrown, Err(ResolverError { message: "boom".into(), code: ErrorCode::Unknown, handled: false }));
}

/// remoteHosts.ts `getRemoteName` and windowsMainService.ts `doResolveRemoteOpenable`: a remote uri's authority
/// wins, else `--remote`.
#[test]
fn remote_authority_of_the_command_line() {
    assert_eq!(remote_name("ssh-remote+vsr-test"), "ssh-remote");
    assert_eq!(remote_name("localhost:8000"), "localhost:8000");
    let of = |args: &[&str]| of_command_line(&crate::argv::parse_and_validate(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>()).unwrap().0);
    assert_eq!(of(&["--folder-uri", "file:///tmp", "--folder-uri", "vscode-remote://ssh-remote%2Bvsr-test/home/test/proj"]).as_deref(), Some("ssh-remote+vsr-test"));
    assert_eq!(of(&["--remote", "ssh-remote+a", "--file-uri", "vscode-remote://ssh-remote+b/x"]).as_deref(), Some("ssh-remote+b"));
    assert_eq!(of(&["--remote", "ssh-remote+a"]).as_deref(), Some("ssh-remote+a"));
    assert_eq!(of(&["--remote", "ssh-remote+a", "proj"]).as_deref(), Some("ssh-remote+a"));
    // `resolveOpenable`: a `file` folder uri opens locally, one of another scheme on `--remote` in its own window.
    assert_eq!(of(&["--remote", "ssh-remote+a", "--folder-uri", "file:///tmp"]), None);
    assert_eq!(of(&["--remote", "ssh-remote+a", "--folder-uri", "memfs:/a"]), None);
    assert_eq!(of(&["--remote", "ssh-remote+a", "--file-uri", "file:///tmp/a.txt"]), None);
    assert_eq!(of(&["--remote", "ssh-remote+a", "--folder-uri", "file:///tmp", "proj"]).as_deref(), Some("ssh-remote+a"));
    assert_eq!(of(&["--remote", ""]), None);
    assert_eq!(of(&["--folder-uri", "file:///tmp"]), None);
}

/// windowsMainService.ts `resolveOpenable`: a `file` folder uri is local whatever `--remote` says, one of another
/// scheme gets `--remote`'s authority (`doResolveRemoteOpenable`).
#[test]
fn a_folder_uri_takes_the_remote_authority_unless_it_is_a_file() {
    let parsed = |args: &[&str]| crate::argv::parse_and_validate(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>()).unwrap().0;
    let remote = parsed(&["--remote", "ssh-remote+a"]);
    assert_eq!(folder_uri_authority(&Uri::parse("memfs:/a").unwrap(), &remote).as_deref(), Some("ssh-remote+a"));
    assert_eq!(folder_uri_authority(&Uri::parse("file:///tmp").unwrap(), &remote), None);
    assert_eq!(folder_uri_authority(&Uri::parse("memfs:/a").unwrap(), &parsed(&["--remote", ""])), None);
}

/// remoteHosts.test.ts 'parseAuthority hostname', 'parseAuthority ipv4' and 'parseAuthority ipv6', and the error of an
/// authority without a port.
#[test]
fn parse_authority_with_port_keeps_an_ipv6_hosts_brackets() {
    assert_eq!(parse_authority_with_port("localhost:8080"), Ok(("localhost", 8080)));
    assert_eq!(parse_authority_with_port("127.0.0.1:8080"), Ok(("127.0.0.1", 8080)));
    assert_eq!(parse_authority_with_port("[2001:0db8:85a3:0000:0000:8a2e:0370:7334]:8080"), Ok(("[2001:0db8:85a3:0000:0000:8a2e:0370:7334]", 8080)));
    for authority in ["localhost", "[2001:0db8:85a3:0000:0000:8a2e:0370:7334]", "host:", "host:8o", "host:+80"] {
        assert_eq!(parse_authority_with_port(authority), Err(format!("Invalid remote authority: {authority}. It must either be a remote of form <remoteName>+<arg> or a remote host of form <host>:<port>.")));
    }
}

/// remoteHosts.test.ts 'isLoopbackHost'.
#[test]
fn loopback_hosts_are_localhost_and_the_loopback_literals_in_any_case() {
    for host in ["localhost", "LOCALHOST", "127.0.0.1", "::1", "[::1]", "[0000:0000:0000:0000:0000:0000:0000:0001]"] {
        assert!(is_loopback_host(host), "{host}");
    }
    for host in ["evil.com", "192.168.0.1", "10.0.0.1", "[2001:0db8:85a3:0000:0000:8a2e:0370:7334]"] {
        assert!(!is_loopback_host(host), "{host}");
    }
}
