//! Test/acceptance helper: remove a stored session token.
//!
//! Usage: `clear_token <server> <username>`

use relay_cli::creds::CredentialStore;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("用法：clear_token <server> <username>");
        std::process::exit(2);
    }
    let store = CredentialStore::new();
    if let Err(error) = store.delete(&args[1], &args[2]) {
        eprintln!("无法删除 token：{error:#}");
        std::process::exit(1);
    }
    println!("token removed");
}
