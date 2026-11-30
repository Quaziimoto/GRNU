use std::env;
use std::path::Path;

fn get_new_directory() -> String {
    let args = env::args().skip(1).collect::<Vec<String>>();

    if args.is_empty() {
        eprintln!("rmkdir: expected one argument, got 0");
        std::process::exit(1);
    }

    else if args.len() == 1 && Path::new(&args[0]).exists() {
        eprintln!("rmkdirL: cannot create directory '{}': directory exists", args[0]);
        std::process::exit(1);
    }
    
    else if args.len() != 1 {
        eprintln!("rmkdir: expected one arguement, got {}", args.len());
        std::process::exit(1);
    }
    args[0].clone()
}

fn make_directory(path: &str) {
    if let Err(e) = std::fs::create_dir(path) {
        eprintln!("rmkdir: {path}: {e}");
        std::process::exit(1);
    }
}

fn main() {
    let path = get_new_directory();
    make_directory(&path);
}