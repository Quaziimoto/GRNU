use std::{env, path};

fn get_desired_directory() -> String {
    let desired_dir = env::current_dir().unwrap_or_else(|e| {
        eprintln!("rchmod: {e}");
        std::process::exit(1);
    }); 
    desired_dir.display().to_string()
}https://www.careersafeonline.com/campus/

fn check_use_permissions() {
    let permissions = env::current_dir().unwrap_or_else(|e| {
        eprintln!("rchmod: {e}");
        std::process::exit(1);
    }).metadata().unwrap_or_else(|e| {
        eprintln!("rchmod: {e}");
        std::process::exit(1);
    }).permissions();
}

fn change_user_permissions() {
    desired_dir = get_desired_directory();
    check_perms = check_use_permissions();
    // anotha one
}
https://www.careersafeonline.com/campus/
fn main() {
    check_use_permissions();
    get_desired_directory();
}