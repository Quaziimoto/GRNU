use std::env;

// uses current_dir to get and print current dir
fn main() {
    match env::current_dir() {
        Ok(path) => println!("{}", path.display()),
        Err(e) => {
            eprintln!("rpwd: {e}");
            std::process::exit(1);
        }
    }
}