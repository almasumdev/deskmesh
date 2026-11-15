//! Makes and uses the key that signs the list of files in a release. The app
//! only trusts what this key has signed.
//!
//!   cargo run -p deskmesh-app --example update_key -- new  <key file>
//!   cargo run -p deskmesh-app --example update_key -- sign <key file> <list file>

use std::error::Error;

use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["new", key] => {
            if std::path::Path::new(key).exists() {
                return Err(format!("{key} already exists").into());
            }
            let document =
                Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).map_err(|e| e.to_string())?;
            write_private(key, document.as_ref())?;
            let pair = Ed25519KeyPair::from_pkcs8(document.as_ref()).map_err(|e| e.to_string())?;
            println!("{}", to_hex(pair.public_key().as_ref()));
        }
        ["sign", key, list] => {
            let document = std::fs::read(key)?;
            let pair = Ed25519KeyPair::from_pkcs8(&document).map_err(|e| e.to_string())?;
            let signature = pair.sign(&std::fs::read(list)?);
            std::fs::write(format!("{list}.sig"), to_hex(signature.as_ref()))?;
        }
        _ => return Err("usage: update_key new <key> | sign <key> <list>".into()),
    }
    Ok(())
}

#[cfg(unix)]
fn write_private(path: &str, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(bytes)
}

#[cfg(not(unix))]
fn write_private(path: &str, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}
