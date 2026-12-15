use remote::connection::{Address, Client};
use remote::management::Management;
use files::FileSystem;

fn main() -> anyhow::Result<()> {
    let port: u16 = std::env::args().nth(1).unwrap().parse()?;
    let address = Address { host: "127.0.0.1".into(), port, connection_token: Some("rscodetest".into()) };
    let client = Client { commit: Some("51e0d0bca59ecc896b935979ab6eb33a77c2c752".into()), quality: Some("stable".into()) };
    let authority = "ssh-remote+test";
    let management = Management::connect(address.clone(), client.clone(), authority, "probe")?;
    let env = remote::environment::environment_data(&management, authority)?;
    println!("os={} arch={} home={:?}", env.os(), env.arch(), env.uri("userHome"));
    let mut fs = remote::fs::RemoteFileSystem::new(management.clone(), true);
    let home = remote::fs::resource(env.uri("userHome"));
    let entries = fs.read_dir(&home).map_err(|e| anyhow::anyhow!("{e}"))?;
    println!("home has {} entries, first: {:?}", entries.len(), entries.iter().take(3).collect::<Vec<_>>());
    let missing = fs.stat(&home.join("does-not-exist-xyz"));
    println!("missing stat: {:?}", missing.err());
    let test = home.join(".rscode-probe.txt");
    fs.write_file(&test, b"hello remote", true, true).map_err(|e| anyhow::anyhow!("{e}"))?;
    println!("read back: {:?}", String::from_utf8(fs.read_file(&test, &|| false).map_err(|e| anyhow::anyhow!("{e}"))?)?);
    fs.delete(&test, false, false).map_err(|e| anyhow::anyhow!("{e}"))?;
    let exts = remote::environment::scan_extensions(&management, "en", &[])?;
    println!("remote extensions: {} e.g. {:?}", exts.len(), exts.iter().take(3).map(|e| e["identifier"]["value"].clone()).collect::<Vec<_>>());
    println!("first ext location: {}", exts[0]["extensionLocation"]);
    let connected = remote::connection::connect(&address, &client, remote::connection::ConnectionType::ExtensionHost, Some(serde_json::json!({"language":"en"})))?;
    println!("exthost first message: {}", connected.first_message);
    let msg = connected.events.recv_timeout(std::time::Duration::from_secs(20))?;
    println!("exthost first event: {:?}", msg);
    Ok(())
}
