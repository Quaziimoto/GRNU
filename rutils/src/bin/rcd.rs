use std::env;

// Rust stop forcing me to use snake_case
// ^ (i lied its grown on me)
fn get_current_directory() -> String {
    // uses the current_dir func in env to get current directory and saves as string
    match env::current_dir() {
        Ok(path) => path.display().to_string(),
        Err(e) => {
            eprintln!("rcd: {e}");
            std::process::exit(1);
        }
    }
}

// actually changes the directory
fn change_directory(path: &str) {
    // if the path is "-", use the OLDPWD environment variable
    let target = if path == "-" {
        env::var("OLDPWD").unwrap_or_else(|_| {
            eprintln!("rcd: OLDPWD not set");
            std::process::exit(1);
        })
    } else {
        path.to_string()
    };
    // error handling for changing directory, if it fails, print error and exit
    if let Err(e) = env::set_current_dir(&target) {
        eprintln!("rcd: {target}: {e}");
        std::process::exit(1);
    }
}

fn main() {
    // gets all command line arguments except the first (the program name)
    let args= env::args().skip(1).collect::<Vec<String>>();

    if args.len() > 1 {
        eprintln!("rcd: too many arguments");
        std::process::exit(1);
    }

    // if user gives no arguements, change to home, otherwise change to the given directory
    let path = if args.is_empty() {
        env::var("HOME")
            .or_else(|_| env::var("USERPROFILE")) // Windows usually has no HOME
            .unwrap_or_else(|_| {
                eprintln!("rcd: HOME not set");
                std::process::exit(1);
            })
    } else {
        args[0].clone()
    };
    change_directory(&path);
    // absolute path, for the shell wrapper to cd into
    println!("{}", get_current_directory());
}