//! Test/acceptance helper: store a session token in the platform credential
//! store, so non-interactive end-to-end runs can exercise authenticated commands.
//!
//! Usage: `store_token <server> <username> <token>`

use relay_cli::creds::CredentialStore;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("用法：store_token <server> <username> <token>");
        std::process::exit(2);
    }
    let store = CredentialStore::new();
    match store.set(&args[1], &args[2], &args[3]) {
        Ok(()) => println!(
            "token stored (credential store available: {})",
            store.is_available()
        ),
        Err(error) => {
            eprintln!("无法保存 token：{error:#}");
            std::process::exit(1);
        }
    }
}
