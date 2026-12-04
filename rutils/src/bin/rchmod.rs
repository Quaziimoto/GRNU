use std::{env, path};

fn get_desired_directory() -> String {
    let desired_dir = env::current_dir().unwrap_or_else(|e| {
        eprintln!("rchmod: {e}");
        std::process::exit(1);
    }); 
    desired_dir.display().to_string()
}

fn check_use_permissions() {
    let permissions = env::current_dir().unwrap_or_else(|e| {
        eprintln!("rchmod: {e}");
        std::process::exit(1);
    }).metadata().unwrap_or_else(|e| {
        eprintln!("rchmod: {e}");
        std::process::exit(1);
    }).permissions();
}

fn main() {
    // placeholder for future functionality
}