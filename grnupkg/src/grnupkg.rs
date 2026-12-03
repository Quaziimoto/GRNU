use serde::Deserialize;
use std::fs;
use std::process::{Command, ExitCode};

// usage for grnupkg apt
const APT_USAGE: &str = "  grnupkg apt update                  download the Debian package list
  grnupkg apt search <query>          find packages by name or description
  grnupkg apt show <package>          show one package
  grnupkg apt install <package>...    install packages and their dependencies
  grnupkg apt remove <package>...     remove installed packages
  grnupkg apt list                    list installed packages
  grnupkg apt run <program> [args]    run an installed program";

// usage for grnupkg aur
const AUR_USAGE: &str = "  grnupkg aur update                  download the AUR package list
  grnupkg aur search <query>          find packages by name or description
  grnupkg aur show <package>          show one package
  grnupkg aur install <package>...    build and install packages and their AUR dependencies
  grnupkg aur remove <package>...     remove installed packages
  grnupkg aur list                    list installed packages
  grnupkg aur run <program> [args]    run an installed program";

// usage for grnupkg dnf
const DNF_USAGE: &str = "  grnupkg dnf update                  download the Fedora package list
  grnupkg dnf search <query>          find packages by name or description
  grnupkg dnf show <package>          show one package
  grnupkg dnf install <package>...    install packages and their dependencies
  grnupkg dnf remove <package>...     remove installed packages
  grnupkg dnf list                    list installed packages
  grnupkg dnf run <program> [args]    run an installed program";

const INDEX_USAGE: &str = "  grnupkg index                       print test-repo/index.toml";

#[derive(Debug, Deserialize)]
#[allow(dead_code)] // fields are only read by the {:#?} print in print_index
struct Index {
    #[serde(rename = "package")]
    packages: Vec<Package>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)] // fields are only read by the {:#?} print in print_index
struct Package {
    name: String,
    version: String,
    #[serde(default)]
    depends: Vec<String>,
    url: String,
    sha256: String,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    let result = match args.as_slice() {
        ["apt", rest @ ..] => apt_command(rest),
        ["dnf", rest @ ..] => dnf_command(rest),
        ["aur", rest @ ..] => aur_command(rest),
        ["index"] => print_index(),
        _ => {
            eprintln!("usage:\n{APT_USAGE}\n{DNF_USAGE}\n{AUR_USAGE}\n{INDEX_USAGE}");
            return ExitCode::FAILURE;
        }
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn apt_command(args: &[&str]) -> apt::Result<ExitCode> {
    let mut apt = apt::Apt::new(apt::Config::default());

    match args {
        ["update"] => {
            println!("downloading package list from {}...", apt.config().mirror);
            apt.update()?;
            println!("done");
        }
        ["search", query] => {
            load_or_update(&mut apt)?;
            for p in apt.search(query) {
                println!("{} {} - {}", p.name, p.version, p.description);
            }
        }
        ["show", name] => {
            load_or_update(&mut apt)?;
            let p = apt.show(name).ok_or_else(|| format!("package not found: {name}"))?;
            println!("Package: {}\nVersion: {}\nDescription: {}", p.name, p.version, p.description);
            let deps: Vec<String> = p.depends.iter().map(|g| g.join(" | ")).collect();
            println!("Depends: {}\nFilename: {}", deps.join(", "), p.filename);
        }
        ["install", names @ ..] if !names.is_empty() => {
            load_or_update(&mut apt)?;
            let plan: Vec<String> = apt.resolve(names)?.iter().map(|p| p.name.clone()).collect();
            if plan.is_empty() {
                println!("already installed");
                return Ok(ExitCode::SUCCESS);
            }
            println!("installing: {}", plan.join(" "));
            for name in apt.install(names)? {
                println!("  installed {name}");
            }
            println!("files are in {}", apt.config().root.display());
        }
        ["remove", names @ ..] if !names.is_empty() => {
            for name in names {
                apt.remove(name)?;
                println!("removed {name}");
            }
        }
        ["list"] => {
            for (name, p) in apt.installed()? {
                println!("{name} {}", p.version);
            }
        }
        ["run", program, rest @ ..] => return run_installed(&apt, program, rest),
        _ => {
            eprintln!("usage:\n{APT_USAGE}");
            return Ok(ExitCode::FAILURE);
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Uses the saved package list, downloading one first if there isn't one yet.
fn load_or_update(apt: &mut apt::Apt) -> apt::Result<()> {
    if apt.load().is_err() {
        println!("no package list yet, downloading...");
        apt.update()?;
    }
    Ok(())
}

/// Runs `<root>/usr/bin/<program>` with the root's library folder on
/// LD_LIBRARY_PATH. Only `usr/lib/<triplet>` is added, not `lib/<triplet>`,
/// which holds Debian's own C library and would clash with the host's.
fn run_installed(apt: &apt::Apt, program: &str, args: &[&str]) -> apt::Result<ExitCode> {
    let root = &apt.config().root;
    let path = ["usr/bin", "bin", "usr/sbin", "sbin"]
        .iter()
        .map(|dir| root.join(dir).join(program))
        .find(|p| p.exists())
        .ok_or_else(|| format!("{program} isn't installed in {}", root.display()))?;

    let triplet = match apt.config().arch.as_str() {
        "amd64" => "x86_64-linux-gnu",
        "arm64" => "aarch64-linux-gnu",
        "i386" => "i386-linux-gnu",
        other => return Err(format!("don't know the library folder for {other}").into()),
    };
    let mut lib_path = root.join("usr/lib").join(triplet).into_os_string();
    if let Some(existing) = std::env::var_os("LD_LIBRARY_PATH") {
        lib_path.push(":");
        lib_path.push(existing);
    }

    let mut cmd = Command::new(&path);
    cmd.args(args).env("LD_LIBRARY_PATH", lib_path);
    run(cmd)
}

/// Runs a command and passes on its exit code.
fn run(mut cmd: Command) -> apt::Result<ExitCode> {
    let status = cmd.status()?;
    Ok(ExitCode::from(status.code().unwrap_or(1) as u8))
}

fn dnf_command(args: &[&str]) -> dnf::Result<ExitCode> {
    let mut dnf = dnf::Dnf::new(dnf::Config::default());

    match args {
        ["update"] => {
            println!("downloading package list from {}...", dnf.config().mirror);
            dnf.update()?;
            println!("done");
        }
        ["search", query] => {
            load_or_update_dnf(&mut dnf)?;
            for p in dnf.search(query) {
                println!("{} {} - {}", p.name, p.version, p.description);
            }
        }
        ["show", name] => {
            load_or_update_dnf(&mut dnf)?;
            let p = dnf.show(name).ok_or_else(|| format!("package not found: {name}"))?;
            println!("Package: {}\nVersion: {}\nArch: {}\nDescription: {}", p.name, p.version, p.arch, p.description);
            let deps: Vec<String> = p.depends.iter().map(|g| g.join(" or ")).collect();
            println!("Requires: {}\nFilename: {}", deps.join(", "), p.filename);
        }
        ["install", names @ ..] if !names.is_empty() => {
            load_or_update_dnf(&mut dnf)?;
            let plan: Vec<String> = dnf.resolve(names)?.iter().map(|p| p.name.clone()).collect();
            if plan.is_empty() {
                println!("already installed");
                return Ok(ExitCode::SUCCESS);
            }
            println!("installing: {}", plan.join(" "));
            for name in dnf.install(names)? {
                println!("  installed {name}");
            }
            println!("files are in {}", dnf.config().root.display());
        }
        ["remove", names @ ..] if !names.is_empty() => {
            for name in names {
                dnf.remove(name)?;
                println!("removed {name}");
            }
        }
        ["list"] => {
            for (name, p) in dnf.installed()? {
                println!("{name} {}", p.version);
            }
        }
        ["run", program, rest @ ..] => {
            let mut cmd = dnf.command(program)?;
            cmd.args(rest.iter());
            return run(cmd);
        }
        _ => {
            eprintln!("usage:\n{DNF_USAGE}");
            return Ok(ExitCode::FAILURE);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn load_or_update_dnf(dnf: &mut dnf::Dnf) -> dnf::Result<()> {
    if dnf.load().is_err() {
        println!("no package list yet, downloading...");
        dnf.update()?;
    }
    Ok(())
}

fn aur_command(args: &[&str]) -> aur::Result<ExitCode> {
    let mut aur = aur::Aur::new(aur::Config::default());

    match args {
        ["update"] => {
            println!("downloading package list from {}...", aur.config().mirror);
            aur.update()?;
            println!("done");
        }
        ["search", query] => {
            load_or_update_aur(&mut aur)?;
            for p in aur.search(query) {
                println!("{} {} - {}", p.name, p.version, p.description);
            }
        }
        ["show", name] => {
            load_or_update_aur(&mut aur)?;
            let p = aur.show(name).ok_or_else(|| format!("package not found: {name}"))?;
            println!("Package: {}\nVersion: {}\nDescription: {}", p.name, p.version, p.description);
            println!("Depends: {}\nMakeDepends: {}", p.depends.join(", "), p.make_depends.join(", "));
            println!("Provides: {}", p.provides.join(", "));
            println!("PKGBUILD: {}/cgit/aur.git/tree/PKGBUILD?h={}", aur.config().mirror, p.package_base);
        }
        ["install", names @ ..] if !names.is_empty() => {
            load_or_update_aur(&mut aur)?;
            let plan: Vec<String> = aur.resolve(names)?.iter().map(|p| p.name.clone()).collect();
            if plan.is_empty() {
                println!("already installed");
                return Ok(ExitCode::SUCCESS);
            }
            println!("building: {}", plan.join(" "));
            for name in aur.install(names)? {
                println!("  installed {name}");
            }
            println!("files are in {}", aur.config().root.display());
        }
        ["remove", names @ ..] if !names.is_empty() => {
            for name in names {
                aur.remove(name)?;
                println!("removed {name}");
            }
        }
        ["list"] => {
            for (name, p) in aur.installed()? {
                println!("{name} {}", p.version);
            }
        }
        ["run", program, rest @ ..] => {
            let mut cmd = aur.command(program)?;
            cmd.args(rest.iter());
            return run(cmd);
        }
        _ => {
            eprintln!("usage:\n{AUR_USAGE}");
            return Ok(ExitCode::FAILURE);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn load_or_update_aur(aur: &mut aur::Aur) -> aur::Result<()> {
    if aur.load().is_err() {
        println!("no package list yet, downloading...");
        aur.update()?;
    }
    Ok(())
}

fn print_index() -> apt::Result<ExitCode> {
    let text = fs::read_to_string("test-repo/index.toml")?;
    let index: Index = toml::from_str(&text)?;
    println!("{index:#?}");
    Ok(ExitCode::SUCCESS)
}
