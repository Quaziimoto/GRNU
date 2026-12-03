//! Stripped-down AUR backend: queries the AUR RPC API and builds packages from PKGBUILDs.
//!
//! Package information comes from the AUR's metadata dump
//! (`packages-meta-ext-v1.json.gz`), downloaded by [`Aur::update`]. To
//! install, each package's PKGBUILD snapshot is downloaded and built with
//! `makepkg`, and the finished `.pkg.tar.*` is unpacked into an install root.
//!
//! ```no_run
//! let mut aur = aur::Aur::new(aur::Config::default());
//! aur.update()?;                 // download the package list
//! aur.install(&["yay"])?;        // build yay (and any AUR dependencies) and install it
//! aur.remove("yay")?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Building needs Arch Linux (or a relative): `makepkg` builds the packages
//! and `pacman -T` checks which dependencies the system already has.
//! Dependencies that aren't on the system and aren't in the AUR (packages
//! from the official repos) are reported, not installed: install them with
//! `pacman` yourself. Searching and showing packages works anywhere.
//!
//! A PKGBUILD is a shell script that `makepkg` runs as you. Anyone can upload
//! to the AUR, so read a PKGBUILD before building it.
//!
//! Not supported yet (this is the "stripped-down" part):
//! - version requirements on AUR dependencies (`pacman -T` does check them for system packages)
//! - `checkdepends` (packages are built with `--nocheck`)
//! - AUR libraries needed at build time: AUR build tools are found
//!   (the root's `usr/bin` is put on `PATH`), their libraries aren't
//! - `.install` scripts inside the built package
//! - checksums of the PKGBUILD snapshot (HTTPS is the only protection)

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Where the AUR is and where to put things.
#[derive(Debug, Clone)]
pub struct Config {
    /// e.g. `https://aur.archlinux.org`
    pub mirror: String,
    /// Where package files are unpacked.
    pub root: PathBuf,
    /// Where the package list, builds and the installed database live.
    pub state: PathBuf,
}

impl Default for Config {
    /// The AUR, installing into `~/.grnupkg/aur/root`.
    fn default() -> Self {
        let base = home_dir().join(".grnupkg").join("aur");
        Config { mirror: "https://aur.archlinux.org".into(), root: base.join("root"), state: base }
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// One package from the AUR metadata. Field names match the AUR's JSON.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Package {
    pub name: String,
    /// The PKGBUILD this package is built from. One PKGBUILD can build
    /// several packages ("split packages").
    pub package_base: String,
    /// `pkgver-pkgrel`, with `epoch:` in front when there is one.
    pub version: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub description: String,
    /// Path of the PKGBUILD snapshot (`.tar.gz`) on the AUR.
    #[serde(rename = "URLPath", default, deserialize_with = "null_as_empty")]
    pub url_path: String,
    /// Run-time dependencies, e.g. `glibc` or `pacman>6.1`.
    #[serde(default)]
    pub depends: Vec<String>,
    /// Needed only to build the package.
    #[serde(default)]
    pub make_depends: Vec<String>,
    /// Other names this package answers to, e.g. `yay-bin` provides `yay`.
    #[serde(default)]
    pub provides: Vec<String>,
    #[serde(default)]
    pub popularity: f64,
}

fn null_as_empty<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

/// A package recorded in the installed database.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstalledPackage {
    pub version: String,
    /// Paths relative to the install root, files and directories.
    pub files: Vec<PathBuf>,
    /// Names from `provides`, without versions.
    #[serde(default)]
    pub provides: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Database {
    #[serde(default)]
    packages: BTreeMap<String, InstalledPackage>,
}

/// Given dependency strings like `glibc` or `pacman>6.1`, returns the ones
/// the system doesn't have.
type HostCheck = Box<dyn Fn(&[&str]) -> Result<Vec<String>>>;

pub struct Aur {
    config: Config,
    http: reqwest::blocking::Client,
    packages: HashMap<String, Package>,
    /// provided name -> package names, most popular first
    providers: HashMap<String, Vec<String>>,
    host_check: HostCheck,
}

impl Aur {
    /// Creates a backend with an empty package list. Call [`Aur::update`]
    /// (download a fresh list) or [`Aur::load`] (use the saved one) next.
    pub fn new(config: Config) -> Self {
        let http = reqwest::blocking::Client::builder()
            .user_agent("grnupkg")
            .connect_timeout(Duration::from_secs(30))
            .timeout(None)
            .build()
            .expect("couldn't build HTTP client");
        Aur {
            config,
            http,
            packages: HashMap::new(),
            providers: HashMap::new(),
            host_check: Box::new(pacman_missing),
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Downloads the AUR's package list and loads it.
    pub fn update(&mut self) -> Result<()> {
        let url = format!("{}/packages-meta-ext-v1.json.gz", self.config.mirror.trim_end_matches('/'));
        let path = self.list_path();
        fs::create_dir_all(path.parent().unwrap())?;
        let tmp = path.with_extension("part");
        io::copy(&mut self.get(&url)?, &mut File::create(&tmp)?)?;
        fs::rename(&tmp, &path)?;
        self.load()
    }

    /// Loads the package list saved by the last [`Aur::update`].
    pub fn load(&mut self) -> Result<()> {
        let path = self.list_path();
        let file = File::open(&path)
            .map_err(|e| format!("can't read {} ({e}); run update first", path.display()))?;
        let mut json = Vec::new();
        flate2::read::GzDecoder::new(BufReader::new(file)).read_to_end(&mut json)?;
        self.load_packages(serde_json::from_slice(&json)?);
        Ok(())
    }

    fn load_packages(&mut self, packages: Vec<Package>) {
        self.packages.clear();
        self.providers.clear();
        for pkg in packages {
            for virt in &pkg.provides {
                self.providers.entry(dep_name(virt).to_string()).or_default().push(pkg.name.clone());
            }
            self.packages.insert(pkg.name.clone(), pkg);
        }
        let popularity = |n: &String| self.packages.get(n).map_or(0.0, |p| p.popularity);
        for names in self.providers.values_mut() {
            names.sort_by(|a, b| popularity(b).total_cmp(&popularity(a)).then(a.cmp(b)));
            names.dedup();
        }
    }

    fn list_path(&self) -> PathBuf {
        self.config.state.join("lists").join("packages-meta-ext-v1.json.gz")
    }

    /// Packages whose name or description contains `query` (case-insensitive).
    pub fn search(&self, query: &str) -> Vec<&Package> {
        let q = query.to_lowercase();
        let mut hits: Vec<&Package> = self
            .packages
            .values()
            .filter(|p| p.name.to_lowercase().contains(&q) || p.description.to_lowercase().contains(&q))
            .collect();
        // Exact name match first, then alphabetical.
        hits.sort_by_key(|p| (p.name != q, p.name.clone()));
        hits
    }

    /// Looks up a package by name, or by a name it provides.
    pub fn show(&self, name: &str) -> Option<&Package> {
        let name = dep_name(name);
        self.packages
            .get(name)
            .or_else(|| self.providers.get(name)?.first().and_then(|p| self.packages.get(p)))
    }

    /// The AUR packages to build for `names`, dependencies first.
    /// Anything already installed, in the root or on the system, is left out.
    ///
    /// Fails if a dependency is neither on the system nor in the AUR, naming
    /// every such dependency so they can be installed with `pacman` first.
    pub fn resolve(&self, names: &[&str]) -> Result<Vec<&Package>> {
        let installed = self.load_db()?.packages;
        let mut seen = HashSet::new();
        let mut plan = Vec::new();
        let mut missing = Vec::new();
        for name in names {
            let pkg = self.show(name).ok_or_else(|| format!("package not found in the AUR: {name}"))?;
            self.visit(pkg, &installed, &mut seen, &mut plan, &mut missing)?;
        }
        if !missing.is_empty() {
            return Err(format!(
                "these dependencies aren't installed and aren't in the AUR: {}\n\
                 install them first with: sudo pacman -S --needed --asdeps {}",
                missing.join(", "),
                missing.iter().map(|d| format!("'{d}'")).collect::<Vec<_>>().join(" ")
            )
            .into());
        }
        Ok(plan)
    }

    fn visit<'a>(
        &'a self,
        pkg: &'a Package,
        installed: &BTreeMap<String, InstalledPackage>,
        seen: &mut HashSet<String>,
        plan: &mut Vec<&'a Package>,
        missing: &mut Vec<String>,
    ) -> Result<()> {
        // `seen` also stops dependency cycles.
        if installed.contains_key(&pkg.name) || !seen.insert(pkg.name.clone()) {
            return Ok(());
        }
        let wanted: Vec<&str> = pkg
            .depends
            .iter()
            .chain(&pkg.make_depends)
            .map(String::as_str)
            .filter(|d| !self.satisfied(dep_name(d), installed, seen))
            .collect();
        if !wanted.is_empty() {
            for dep in (self.host_check)(&wanted)? {
                // An earlier dependency may have pulled this one in.
                if self.satisfied(dep_name(&dep), installed, seen) {
                    continue;
                }
                match self.show(&dep) {
                    Some(aur_dep) => self.visit(aur_dep, installed, seen, plan, missing)?,
                    None if !missing.contains(&dep) => missing.push(dep),
                    None => {}
                }
            }
        }
        plan.push(pkg);
        Ok(())
    }

    /// Whether `name` is installed in the root or already part of the plan.
    fn satisfied(&self, name: &str, installed: &BTreeMap<String, InstalledPackage>, seen: &HashSet<String>) -> bool {
        installed.contains_key(name)
            || installed.values().any(|p| p.provides.iter().any(|v| v == name))
            || seen.contains(name)
            || self.providers.get(name).is_some_and(|ps| ps.iter().any(|p| seen.contains(p)))
    }

    /// Builds and installs `names` and their AUR dependencies.
    /// Returns the names installed.
    pub fn install(&self, names: &[&str]) -> Result<Vec<String>> {
        let plan = self.resolve(names)?;
        let mut db = self.load_db()?;
        let mut done = Vec::new();
        // One PKGBUILD can build several of the packages we need.
        let mut built: HashMap<&str, PathBuf> = HashMap::new();
        for pkg in plan {
            let out_dir = match built.get(pkg.package_base.as_str()) {
                Some(dir) => dir.clone(),
                None => {
                    let dir = self.build(pkg)?;
                    built.insert(&pkg.package_base, dir.clone());
                    dir
                }
            };
            let (file, version) = find_built(&out_dir, &pkg.name)?;
            let files = extract_pkg(&file, &self.config.root)?;
            let provides = pkg.provides.iter().map(|p| dep_name(p).to_string()).collect();
            db.packages.insert(pkg.name.clone(), InstalledPackage { version, files, provides });
            // Save after every package so a failure part-way keeps what was done.
            self.save_db(&db)?;
            done.push(pkg.name.clone());
        }
        Ok(done)
    }

    /// Downloads `pkg`'s PKGBUILD snapshot and runs `makepkg` on it.
    /// Returns the folder holding the built package files.
    pub fn build(&self, pkg: &Package) -> Result<PathBuf> {
        let base = &pkg.package_base;
        if base.is_empty() || base.contains(['/', '\\']) || base.starts_with('.') {
            return Err(format!("bad package base name: {base:?}").into());
        }
        let builds = self.config.state.join("build");
        let src_dir = builds.join(base);
        let out_dir = self.config.state.join("packages").join(base);
        for dir in [&src_dir, &out_dir] {
            if dir.exists() {
                fs::remove_dir_all(dir)?;
            }
        }
        fs::create_dir_all(&builds)?;
        fs::create_dir_all(&out_dir)?;

        // The snapshot is a .tar.gz holding one folder named after the package base.
        let url = format!("{}{}", self.config.mirror.trim_end_matches('/'), pkg.url_path);
        let snapshot = flate2::read::GzDecoder::new(self.get(&url)?);
        tar::Archive::new(snapshot).unpack(&builds)?; // unpack refuses paths outside `builds`
        if !src_dir.join("PKGBUILD").exists() {
            return Err(format!("the snapshot for {base} has no PKGBUILD").into());
        }

        // AUR build tools installed in the root (from `make_depends`) are
        // found through PATH.
        let mut path = self.config.root.join("usr/bin").into_os_string();
        if let Some(existing) = std::env::var_os("PATH") {
            path.push(":");
            path.push(existing);
        }
        let status = Command::new("makepkg")
            // Dependencies were checked by `resolve`; makepkg can't see the
            // ones installed in the root, so it mustn't check again.
            .args(["--nodeps", "--nocheck", "--force", "--clean", "--noconfirm"])
            .current_dir(&src_dir)
            .env("PKGDEST", &out_dir)
            .env("PATH", path)
            .status()
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => "makepkg not found: building AUR packages needs Arch Linux".into(),
                _ => format!("couldn't run makepkg: {e}"),
            })?;
        if !status.success() {
            return Err(format!("makepkg failed for {base} ({status}); the build is in {}", src_dir.display()).into());
        }
        Ok(out_dir)
    }

    /// Deletes an installed package's files. Doesn't check whether other
    /// packages depend on it. Directories still in use are kept.
    pub fn remove(&self, name: &str) -> Result<()> {
        let mut db = self.load_db()?;
        let pkg = db.packages.remove(name).ok_or_else(|| format!("{name} is not installed"))?;

        let mut dirs = Vec::new();
        for rel in &pkg.files {
            let path = self.config.root.join(rel);
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => dirs.push(path),
                Ok(_) => fs::remove_file(&path)?,
                Err(_) => {} // already gone
            }
        }
        // Deepest first. remove_dir fails on non-empty directories, which is
        // what we want: they still hold other packages' files.
        dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        for dir in dirs {
            let _ = fs::remove_dir(dir);
        }
        self.save_db(&db)
    }

    /// Everything in the installed database.
    pub fn installed(&self) -> Result<BTreeMap<String, InstalledPackage>> {
        Ok(self.load_db()?.packages)
    }

    /// A command that runs an installed program, with the root's
    /// `usr/lib` on LD_LIBRARY_PATH. The rest of its libraries come from the
    /// system, which is fine because AUR packages are built against it.
    pub fn command(&self, program: &str) -> Result<Command> {
        let root = &self.config.root;
        let path = ["usr/bin", "usr/sbin", "opt"]
            .iter()
            .map(|dir| root.join(dir).join(program))
            .find(|p| p.is_file())
            .ok_or_else(|| format!("{program} isn't installed in {}", root.display()))?;
        let mut lib_path = root.join("usr/lib").into_os_string();
        if let Some(existing) = std::env::var_os("LD_LIBRARY_PATH") {
            lib_path.push(":");
            lib_path.push(existing);
        }
        let mut cmd = Command::new(path);
        cmd.env("LD_LIBRARY_PATH", lib_path);
        Ok(cmd)
    }

    fn db_path(&self) -> PathBuf {
        self.config.state.join("installed.toml")
    }

    fn load_db(&self) -> Result<Database> {
        match fs::read_to_string(self.db_path()) {
            Ok(text) => Ok(toml::from_str(&text)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Database::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn save_db(&self, db: &Database) -> Result<()> {
        fs::create_dir_all(&self.config.state)?;
        fs::write(self.db_path(), toml::to_string(db)?)?;
        Ok(())
    }

    fn get(&self, url: &str) -> Result<reqwest::blocking::Response> {
        Ok(self.http.get(url).send()?.error_for_status()?)
    }
}

/// Asks pacman which of `deps` the system doesn't have.
fn pacman_missing(deps: &[&str]) -> Result<Vec<String>> {
    let out = Command::new("pacman").arg("-T").args(deps).output().map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => {
            "pacman not found: installing AUR packages needs Arch Linux".to_string()
        }
        _ => format!("couldn't run pacman: {e}"),
    })?;
    // 0: all there. 127: the missing ones are printed, one per line.
    match out.status.code() {
        Some(0) => Ok(vec![]),
        Some(127) => Ok(String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect()),
        _ => Err(format!("pacman -T failed: {}", String::from_utf8_lossy(&out.stderr).trim()).into()),
    }
}

/// `pacman>6.1` -> `pacman`
pub fn dep_name(dep: &str) -> &str {
    dep.split(['<', '>', '=']).next().unwrap_or("").trim()
}

/// Finds the package file `makepkg` built for `name` in `dir`.
/// Returns its path and version.
///
/// Package files are named `<name>-<pkgver>-<pkgrel>-<arch>.pkg.tar.<ext>`.
/// Only the name can contain `-`, so it's whatever is left after the last
/// three parts. Looking by name skips `-debug` packages and the other
/// packages of a split PKGBUILD.
pub fn find_built(dir: &Path, name: &str) -> Result<(PathBuf, String)> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let Some((stem, _ext)) = file_name.split_once(".pkg.tar") else { continue };
        if file_name.ends_with(".sig") {
            continue;
        }
        let mut parts = stem.rsplitn(4, '-');
        let (_arch, rel, ver, pkg_name) = (parts.next(), parts.next(), parts.next(), parts.next());
        if let (Some(rel), Some(ver), Some(pkg_name)) = (rel, ver, pkg_name) {
            if pkg_name == name {
                return Ok((path.clone(), format!("{ver}-{rel}")));
            }
        }
    }
    Err(format!("makepkg didn't build a package named {name} (see {})", dir.display()).into())
}

/// Unpacks a built `.pkg.tar.*` into `root`, leaving out pacman's own
/// files (`.PKGINFO`, `.MTREE`, ...). Returns every path written, relative to `root`.
pub fn extract_pkg(pkg: &Path, root: &Path) -> Result<Vec<PathBuf>> {
    fs::create_dir_all(root)?;
    let file = BufReader::new(File::open(pkg)?);
    let name = pkg.to_string_lossy();
    let reader: Box<dyn Read> = if name.ends_with(".zst") {
        Box::new(zstd::Decoder::new(file)?)
    } else if name.ends_with(".xz") {
        Box::new(xz2::read::XzDecoder::new(file))
    } else if name.ends_with(".gz") {
        Box::new(flate2::read::GzDecoder::new(file))
    } else if name.ends_with(".tar") {
        Box::new(file)
    } else {
        return Err(format!("{}: unsupported package compression", pkg.display()).into());
    };

    let mut files = Vec::new();
    for entry in tar::Archive::new(reader).entries()? {
        let mut entry = entry?;
        let rel: PathBuf = entry
            .path()?
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .collect();
        if rel.as_os_str().is_empty() || rel.to_string_lossy().starts_with('.') {
            continue;
        }
        // unpack_in refuses paths that would land outside `root`.
        if entry.unpack_in(root)? {
            files.push(rel);
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const META: &str = r#"[
{"ID":1,"Name":"yay","PackageBase":"yay","Version":"13.1.0-1","Description":"Yet another yogurt. Pacman wrapper and AUR helper written in go.","URLPath":"/cgit/aur.git/snapshot/yay.tar.gz","Depends":["pacman>6.1","git"],"MakeDepends":["go>=1.26"],"Popularity":9.3},
{"ID":2,"Name":"yay-bin","PackageBase":"yay-bin","Version":"13.1.0-1","Description":null,"URLPath":"/cgit/aur.git/snapshot/yay-bin.tar.gz","Depends":["pacman>6.1","git"],"Provides":["yay=13.1.0"],"Popularity":5.0},
{"ID":3,"Name":"app","PackageBase":"app","Version":"1.0-1","Description":"An app","URLPath":"/cgit/aur.git/snapshot/app.tar.gz","Depends":["libfoo","glibc"],"MakeDepends":["buildtool"]},
{"ID":4,"Name":"libfoo","PackageBase":"foo","Version":"2:2.0-3","Description":"Foo library","URLPath":"/cgit/aur.git/snapshot/foo.tar.gz","Depends":["app-helper"]},
{"ID":5,"Name":"buildtool-git","PackageBase":"buildtool-git","Version":"r10.abc-1","Description":"A build tool","URLPath":"/cgit/aur.git/snapshot/buildtool-git.tar.gz","Provides":["buildtool"]},
{"ID":6,"Name":"needs-repo","PackageBase":"needs-repo","Version":"1-1","Description":"x","URLPath":"/x.tar.gz","Depends":["qt6-base","missing-lib>=2"]}
]"#;

    /// Pretends the system has glibc, pacman, git and go, and nothing else.
    fn aur_with(state: &Path) -> Aur {
        let config = Config { root: state.join("root"), state: state.to_path_buf(), ..Config::default() };
        let mut aur = Aur::new(config);
        aur.load_packages(serde_json::from_str(META).unwrap());
        aur.host_check = Box::new(|deps| {
            let host = ["glibc", "pacman", "git", "go"];
            Ok(deps.iter().filter(|d| !host.contains(&dep_name(d))).map(|d| d.to_string()).collect())
        });
        aur
    }

    #[test]
    fn parses_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let aur = aur_with(dir.path());
        let yay = aur.show("yay").unwrap();
        assert_eq!(yay.package_base, "yay");
        assert_eq!(yay.version, "13.1.0-1");
        assert_eq!(yay.url_path, "/cgit/aur.git/snapshot/yay.tar.gz");
        assert_eq!(yay.depends, ["pacman>6.1", "git"]);
        assert_eq!(yay.make_depends, ["go>=1.26"]);
        assert_eq!(aur.show("yay-bin").unwrap().description, "", "null description");
        assert_eq!(aur.show("buildtool").unwrap().name, "buildtool-git");
    }

    #[test]
    fn strips_versions_from_dependencies() {
        assert_eq!(dep_name("pacman>6.1"), "pacman");
        assert_eq!(dep_name("go>=1.26"), "go");
        assert_eq!(dep_name("yay=13.1.0"), "yay");
        assert_eq!(dep_name("glibc"), "glibc");
    }

    #[test]
    fn resolves_aur_dependencies_first() {
        let dir = tempfile::tempdir().unwrap();
        let aur = aur_with(dir.path());
        let plan: Vec<_> = aur.resolve(&["yay"]).unwrap().iter().map(|p| p.name.clone()).collect();
        assert_eq!(plan, ["yay"], "everything else is on the system");

        // app needs libfoo (AUR) and buildtool (provided by buildtool-git);
        // libfoo needs app-helper, which is nowhere.
        let err = aur.resolve(&["app"]).unwrap_err().to_string();
        assert!(err.contains("app-helper") && err.contains("pacman -S"), "{err}");
    }

    #[test]
    fn resolve_uses_providers_and_skips_installed() {
        let dir = tempfile::tempdir().unwrap();
        let aur = aur_with(dir.path());
        let mut db = Database::default();
        db.packages.insert(
            "app-helper-git".into(),
            InstalledPackage { version: "1".into(), files: vec![], provides: vec!["app-helper".into()] },
        );
        aur.save_db(&db).unwrap();
        let plan: Vec<_> = aur.resolve(&["app"]).unwrap().iter().map(|p| p.name.clone()).collect();
        assert_eq!(plan, ["libfoo", "buildtool-git", "app"]);
    }

    #[test]
    fn resolve_lists_every_missing_dependency() {
        let dir = tempfile::tempdir().unwrap();
        let aur = aur_with(dir.path());
        let err = aur.resolve(&["needs-repo"]).unwrap_err().to_string();
        assert!(err.contains("qt6-base, missing-lib>=2"), "{err}");
    }

    #[test]
    fn search_matches_name_and_description() {
        let dir = tempfile::tempdir().unwrap();
        let aur = aur_with(dir.path());
        let names: Vec<_> = aur.search("yay").iter().map(|p| p.name.clone()).collect();
        assert_eq!(names, ["yay", "yay-bin"]);
        let names: Vec<_> = aur.search("LIBRARY").iter().map(|p| p.name.clone()).collect();
        assert_eq!(names, ["libfoo"]);
    }

    #[test]
    fn finds_the_right_built_package() {
        let dir = tempfile::tempdir().unwrap();
        for f in [
            "libfoo-2.0-3-x86_64.pkg.tar.zst",
            "libfoo-debug-2.0-3-x86_64.pkg.tar.zst",
            "libfoo-docs-2.0-3-any.pkg.tar.zst",
            "libfoo-2.0-3-x86_64.pkg.tar.zst.sig",
        ] {
            fs::write(dir.path().join(f), "").unwrap();
        }
        let (path, version) = find_built(dir.path(), "libfoo").unwrap();
        assert_eq!(path.file_name().unwrap(), "libfoo-2.0-3-x86_64.pkg.tar.zst");
        assert_eq!(version, "2.0-3");
        assert_eq!(find_built(dir.path(), "libfoo-docs").unwrap().1, "2.0-3");
        assert!(find_built(dir.path(), "libbar").is_err());
    }

    /// Builds a minimal zstd'd package holding `.PKGINFO` and `usr/bin/hello`.
    fn make_pkg(path: &Path) {
        let zst = zstd::Encoder::new(File::create(path).unwrap(), 0).unwrap();
        let mut tar = tar::Builder::new(zst);
        let mut add = |name: &str, body: &[u8], dir: bool| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(if dir { tar::EntryType::Directory } else { tar::EntryType::Regular });
            h.set_mode(0o755);
            h.set_size(body.len() as u64);
            h.set_cksum();
            tar.append_data(&mut h, name, body).unwrap();
        };
        add(".PKGINFO", b"pkgname = hello\n", false);
        add("usr/", b"", true);
        add("usr/bin/", b"", true);
        add("usr/bin/hello", b"#!/bin/sh\necho hello\n", false);
        tar.into_inner().unwrap().finish().unwrap().flush().unwrap();
    }

    #[test]
    fn extracts_package_and_removes_it_again() {
        let dir = tempfile::tempdir().unwrap();
        // Windows file names can't hold ':', so no epoch here.
        let pkg = dir.path().join("hello-1.0-1-x86_64.pkg.tar.zst");
        make_pkg(&pkg);

        let aur = aur_with(dir.path());
        let root = &aur.config().root;
        let files = extract_pkg(&pkg, root).unwrap();
        assert_eq!(files, [PathBuf::from("usr"), PathBuf::from("usr/bin"), PathBuf::from("usr/bin/hello")]);
        assert!(!root.join(".PKGINFO").exists());
        assert_eq!(fs::read_to_string(root.join("usr/bin/hello")).unwrap(), "#!/bin/sh\necho hello\n");

        let mut db = Database::default();
        db.packages.insert("hello".into(), InstalledPackage { version: "1.0-1".into(), files, provides: vec![] });
        aur.save_db(&db).unwrap();
        aur.remove("hello").unwrap();
        assert!(!root.join("usr").exists());
        assert!(aur.installed().unwrap().is_empty());
    }
}
