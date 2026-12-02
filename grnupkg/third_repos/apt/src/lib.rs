//! Stripped-down APT backend.
//!
//! Downloads a Debian/Ubuntu package list, works out dependencies, downloads
//! `.deb` files, checks their SHA-256 and unpacks them into an install root.
//!
//! ```no_run
//! let mut apt = apt::Apt::new(apt::Config::default());
//! apt.update()?;                 // like `apt update`
//! apt.install(&["jq"])?;         // like `apt install jq`
//! apt.remove("jq")?;             // like `apt remove jq`
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Not supported yet (this is the "stripped-down" part):
//! - GPG verification of the repo (HTTPS is the only protection on the package list)
//! - version requirements in dependencies, e.g. the `(>= 2.34)` in `libc6 (>= 2.34)`
//! - maintainer scripts (`preinst`, `postinst`, ...) inside `control.tar`
//! - more than one version of the same package in a repo

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Which repo to use and where to put things.
#[derive(Debug, Clone)]
pub struct Config {
    /// e.g. `https://deb.debian.org/debian` or `http://archive.ubuntu.com/ubuntu`
    pub mirror: String,
    /// e.g. `bookworm` (Debian 12) or `noble` (Ubuntu 24.04)
    pub suite: String,
    /// e.g. `main`
    pub component: String,
    /// e.g. `amd64` or `arm64`
    pub arch: String,
    /// Where package files are unpacked.
    pub root: PathBuf,
    /// Where the package list, downloaded `.deb`s and the installed database live.
    pub state: PathBuf,
}

impl Default for Config {
    /// Debian 12, installing into `~/.grnupkg/apt/root`.
    fn default() -> Self {
        let base = home_dir().join(".grnupkg").join("apt");
        Config {
            mirror: "https://deb.debian.org/debian".into(),
            suite: "bookworm".into(),
            component: "main".into(),
            arch: "amd64".into(),
            root: base.join("root"),
            state: base,
        }
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// One entry from the repo's `Packages` list.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Package {
    pub name: String,
    pub version: String,
    /// First line of the description.
    pub description: String,
    /// `Depends` + `Pre-Depends`. Every inner list must be satisfied by
    /// any one of its alternatives (`a | b`).
    pub depends: Vec<Vec<String>>,
    /// Virtual package names this package stands in for.
    pub provides: Vec<String>,
    /// Path of the `.deb` relative to the mirror.
    pub filename: String,
    pub sha256: String,
}

/// A package recorded in the installed database.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstalledPackage {
    pub version: String,
    /// Paths relative to the install root, files and directories.
    pub files: Vec<PathBuf>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Database {
    #[serde(default)]
    packages: BTreeMap<String, InstalledPackage>,
}

pub struct Apt {
    config: Config,
    http: reqwest::blocking::Client,
    packages: HashMap<String, Package>,
    /// virtual name -> real package names
    providers: HashMap<String, Vec<String>>,
}

impl Apt {
    /// Creates a backend with an empty package list. Call [`Apt::update`]
    /// (download a fresh list) or [`Apt::load`] (use the saved one) next.
    pub fn new(config: Config) -> Self {
        let http = reqwest::blocking::Client::builder()
            .user_agent("grnupkg")
            .connect_timeout(Duration::from_secs(30))
            .timeout(None) // large .debs can take longer than the 30s default
            .build()
            .expect("couldn't build HTTP client");
        Apt { config, http, packages: HashMap::new(), providers: HashMap::new() }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Downloads a fresh package list and loads it (like `apt update`).
    pub fn update(&mut self) -> Result<()> {
        let c = &self.config;
        let url = format!(
            "{}/dists/{}/{}/binary-{}/Packages.xz",
            c.mirror.trim_end_matches('/'),
            c.suite,
            c.component,
            c.arch
        );
        let mut text = String::new();
        xz2::read::XzDecoder::new(self.get(&url)?).read_to_string(&mut text)?;

        let path = self.list_path();
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, &text)?;
        self.load_text(&text);
        Ok(())
    }

    /// Loads the package list saved by the last [`Apt::update`].
    pub fn load(&mut self) -> Result<()> {
        let path = self.list_path();
        let text = fs::read_to_string(&path).map_err(|e| {
            format!("can't read {} ({e}); run update first", path.display())
        })?;
        self.load_text(&text);
        Ok(())
    }

    fn load_text(&mut self, text: &str) {
        self.packages.clear();
        self.providers.clear();
        for pkg in parse_packages(text) {
            for virt in &pkg.provides {
                self.providers.entry(virt.clone()).or_default().push(pkg.name.clone());
            }
            self.packages.insert(pkg.name.clone(), pkg);
        }
    }

    fn list_path(&self) -> PathBuf {
        let c = &self.config;
        self.config
            .state
            .join("lists")
            .join(format!("{}_{}_{}_Packages", c.suite, c.component, c.arch))
    }

    /// Packages whose name or description contains `query` (case-insensitive).
    pub fn search(&self, query: &str) -> Vec<&Package> {
        let q = query.to_lowercase();
        let mut hits: Vec<&Package> = self
            .packages
            .values()
            .filter(|p| p.name.contains(&q) || p.description.to_lowercase().contains(&q))
            .collect();
        // Exact name match first, then alphabetical.
        hits.sort_by_key(|p| (p.name != q, p.name.clone()));
        hits
    }

    /// Looks up a package by name, or by a virtual name it provides.
    pub fn show(&self, name: &str) -> Option<&Package> {
        self.packages
            .get(name)
            .or_else(|| self.providers.get(name)?.first().and_then(|p| self.packages.get(p)))
    }

    /// The packages to install for `names`, dependencies first.
    /// Anything already installed is left out.
    pub fn resolve(&self, names: &[&str]) -> Result<Vec<&Package>> {
        let installed = self.load_db()?.packages;
        let mut seen = HashSet::new();
        let mut plan = Vec::new();
        for name in names {
            let pkg = self.show(name).ok_or_else(|| format!("package not found: {name}"))?;
            self.visit(pkg, &installed, &mut seen, &mut plan)?;
        }
        Ok(plan)
    }

    fn visit<'a>(
        &'a self,
        pkg: &'a Package,
        installed: &BTreeMap<String, InstalledPackage>,
        seen: &mut HashSet<String>,
        plan: &mut Vec<&'a Package>,
    ) -> Result<()> {
        // `seen` also stops dependency cycles.
        if installed.contains_key(&pkg.name) || !seen.insert(pkg.name.clone()) {
            return Ok(());
        }
        for group in &pkg.depends {
            let have = |n: &str| installed.contains_key(n) || seen.contains(n);
            let satisfied = group.iter().any(|alt| {
                have(alt) || self.providers.get(alt).is_some_and(|ps| ps.iter().any(|p| have(p)))
            });
            if satisfied {
                continue;
            }
            let dep = group.iter().find_map(|alt| self.show(alt)).ok_or_else(|| {
                format!("{} needs {}, which isn't in the repo", pkg.name, group.join(" | "))
            })?;
            self.visit(dep, installed, seen, plan)?;
        }
        plan.push(pkg);
        Ok(())
    }

    /// Installs `names` and their dependencies. Returns the names installed.
    pub fn install(&self, names: &[&str]) -> Result<Vec<String>> {
        let plan = self.resolve(names)?;
        let mut db = self.load_db()?;
        let mut done = Vec::new();
        for pkg in plan {
            let deb = self.download(pkg)?;
            let files = extract_deb(&deb, &self.config.root)?;
            db.packages.insert(
                pkg.name.clone(),
                InstalledPackage { version: pkg.version.clone(), files },
            );
            // Save after every package so a failure part-way keeps what was done.
            self.save_db(&db)?;
            done.push(pkg.name.clone());
        }
        Ok(done)
    }

    /// Downloads a package's `.deb` into the cache and checks its SHA-256.
    /// Reuses an already-downloaded file if its checksum matches.
    pub fn download(&self, pkg: &Package) -> Result<PathBuf> {
        // Only the last part of `Filename`, so a bad entry can't write outside the cache.
        let file_name = Path::new(&pkg.filename)
            .file_name()
            .ok_or_else(|| format!("{} has no Filename", pkg.name))?;
        let dir = self.config.state.join("archives");
        fs::create_dir_all(&dir)?;
        let path = dir.join(file_name);

        if path.exists() && sha256_of(File::open(&path)?)?.eq_ignore_ascii_case(&pkg.sha256) {
            return Ok(path);
        }

        let url = format!("{}/{}", self.config.mirror.trim_end_matches('/'), pkg.filename);
        let tmp = path.with_extension("part");
        let mut out = HashingWriter { inner: BufWriter::new(File::create(&tmp)?), hasher: Sha256::new() };
        io::copy(&mut self.get(&url)?, &mut out)?;
        let HashingWriter { mut inner, hasher } = out;
        inner.flush()?;
        drop(inner); // close the file before renaming (needed on Windows)
        let got = hex(&hasher.finalize());

        if !got.eq_ignore_ascii_case(&pkg.sha256) {
            fs::remove_file(&tmp).ok();
            return Err(format!(
                "checksum mismatch for {}: expected {}, got {got}",
                pkg.name, pkg.sha256
            )
            .into());
        }
        fs::rename(&tmp, &path)?;
        Ok(path)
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

/// Parses a `Packages` file: blocks of `Key: Value` lines separated by blank lines.
pub fn parse_packages(text: &str) -> Vec<Package> {
    let mut out = Vec::new();
    let mut block: Vec<&str> = Vec::new();
    for line in text.lines().chain(std::iter::once("")) {
        if line.trim().is_empty() {
            if let Some(pkg) = parse_block(&block) {
                out.push(pkg);
            }
            block.clear();
        } else {
            block.push(line);
        }
    }
    out
}

fn parse_block(lines: &[&str]) -> Option<Package> {
    let mut fields: HashMap<&str, String> = HashMap::new();
    let mut last: Option<&str> = None;
    for line in lines {
        if line.starts_with(' ') || line.starts_with('\t') {
            // Continuation of the previous field.
            if let Some(key) = last {
                let value = fields.get_mut(key).unwrap();
                value.push('\n');
                value.push_str(line.trim());
            }
        } else if let Some((key, value)) = line.split_once(':') {
            fields.insert(key, value.trim().to_string());
            last = Some(key);
        }
    }

    let field = |k: &str| fields.get(k).cloned().unwrap_or_default();
    let mut depends = parse_depends(&field("Pre-Depends"));
    depends.extend(parse_depends(&field("Depends")));

    let pkg = Package {
        name: field("Package"),
        version: field("Version"),
        description: field("Description").lines().next().unwrap_or("").to_string(),
        depends,
        provides: parse_depends(&field("Provides")).into_iter().flatten().collect(),
        filename: field("Filename"),
        sha256: field("SHA256"),
    };
    (!pkg.name.is_empty() && !pkg.filename.is_empty()).then_some(pkg)
}

/// Parses `a (>= 1.0), b | c:any, d [amd64]` into `[[a], [b, c], [d]]`.
/// Version requirements, architecture qualifiers and lists are dropped.
pub fn parse_depends(s: &str) -> Vec<Vec<String>> {
    s.split(',')
        .map(|group| {
            group
                .split('|')
                .filter_map(|alt| {
                    let name = alt.trim().split([' ', '(', '[', '<']).next()?;
                    let name = name.split(':').next()?;
                    (!name.is_empty()).then(|| name.to_string())
                })
                .collect::<Vec<_>>()
        })
        .filter(|g| !g.is_empty())
        .collect()
}

/// Unpacks the `data.tar.*` part of a `.deb` into `root`.
/// Returns every path written, relative to `root`.
pub fn extract_deb(deb: &Path, root: &Path) -> Result<Vec<PathBuf>> {
    fs::create_dir_all(root)?;
    let mut archive = ar::Archive::new(File::open(deb)?);
    while let Some(entry) = archive.next_entry() {
        let entry = entry?;
        let name = String::from_utf8_lossy(entry.header().identifier()).trim().to_string();
        let reader: Box<dyn Read> = match name.as_str() {
            "data.tar" => Box::new(entry),
            "data.tar.gz" => Box::new(flate2::read::GzDecoder::new(entry)),
            "data.tar.xz" => Box::new(xz2::read::XzDecoder::new(entry)),
            "data.tar.zst" => Box::new(zstd::Decoder::new(entry)?),
            n if n.starts_with("data.tar") => {
                return Err(format!("{}: unsupported compression {n}", deb.display()).into());
            }
            _ => continue,
        };

        let mut files = Vec::new();
        for entry in tar::Archive::new(reader).entries()? {
            let mut entry = entry?;
            // "./usr/bin/jq" -> "usr/bin/jq"
            let rel: PathBuf = entry
                .path()?
                .components()
                .filter(|c| matches!(c, Component::Normal(_)))
                .collect();
            // unpack_in refuses paths that would land outside `root`.
            if entry.unpack_in(root)? && !rel.as_os_str().is_empty() {
                files.push(rel);
            }
        }
        return Ok(files);
    }
    Err(format!("{}: no data.tar inside", deb.display()).into())
}

struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn sha256_of(mut r: impl Read) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKAGES: &str = "\
Package: jq
Version: 1.6-2.1
Depends: libc6 (>= 2.34), libjq1 (= 1.6-2.1)
Description: lightweight and flexible command-line JSON processor
 jq is like sed for JSON data.
Filename: pool/main/j/jq/jq_1.6-2.1_amd64.deb
SHA256: aaaa

Package: libjq1
Version: 1.6-2.1
Pre-Depends: libc6
Depends: libonig5 | libonig-alt
Filename: pool/main/j/jq/libjq1_1.6-2.1_amd64.deb
SHA256: bbbb

Package: libonig5
Version: 6.9.8
Depends: libc6:any
Filename: pool/main/libo/libonig/libonig5_6.9.8_amd64.deb
SHA256: cccc

Package: libc6
Version: 2.36-9
Provides: libc-virtual (= 2.36)
Filename: pool/main/g/glibc/libc6_2.36-9_amd64.deb
SHA256: dddd
";

    fn apt_with(text: &str, state: &Path) -> Apt {
        let config = Config {
            root: state.join("root"),
            state: state.to_path_buf(),
            ..Config::default()
        };
        let mut apt = Apt::new(config);
        apt.load_text(text);
        apt
    }

    #[test]
    fn parses_packages_file() {
        let pkgs = parse_packages(PACKAGES);
        assert_eq!(pkgs.len(), 4);
        let jq = &pkgs[0];
        assert_eq!(jq.name, "jq");
        assert_eq!(jq.version, "1.6-2.1");
        assert_eq!(jq.description, "lightweight and flexible command-line JSON processor");
        assert_eq!(jq.depends, vec![vec!["libc6"], vec!["libjq1"]]);
        assert_eq!(jq.filename, "pool/main/j/jq/jq_1.6-2.1_amd64.deb");
        assert_eq!(jq.sha256, "aaaa");
        assert_eq!(pkgs[1].depends, vec![vec!["libc6"], vec!["libonig5", "libonig-alt"]]);
        assert_eq!(pkgs[3].provides, vec!["libc-virtual"]);
    }

    #[test]
    fn parses_depends_syntax() {
        assert_eq!(
            parse_depends("a (>= 1.0), b | c:any, d [amd64], "),
            vec![vec!["a"], vec!["b", "c"], vec!["d"]]
        );
        assert!(parse_depends("").is_empty());
    }

    #[test]
    fn resolves_dependencies_first() {
        let dir = tempfile::tempdir().unwrap();
        let apt = apt_with(PACKAGES, dir.path());
        let plan: Vec<_> = apt.resolve(&["jq"]).unwrap().iter().map(|p| p.name.clone()).collect();
        assert_eq!(plan, ["libc6", "libonig5", "libjq1", "jq"]);
    }

    #[test]
    fn resolve_skips_installed_and_finds_virtual_names() {
        let dir = tempfile::tempdir().unwrap();
        let apt = apt_with(PACKAGES, dir.path());
        let mut db = Database::default();
        db.packages.insert(
            "libc6".into(),
            InstalledPackage { version: "2.36-9".into(), files: vec![] },
        );
        apt.save_db(&db).unwrap();

        let plan: Vec<_> = apt.resolve(&["libonig5"]).unwrap().iter().map(|p| p.name.clone()).collect();
        assert_eq!(plan, ["libonig5"]);
        assert_eq!(apt.show("libc-virtual").unwrap().name, "libc6");
    }

    #[test]
    fn resolve_reports_missing_dependency() {
        let dir = tempfile::tempdir().unwrap();
        let apt = apt_with("Package: a\nDepends: ghost\nFilename: a.deb\nSHA256: x\n", dir.path());
        let err = apt.resolve(&["a"]).unwrap_err().to_string();
        assert!(err.contains("ghost"), "{err}");
    }

    /// Builds a minimal .deb with a gzip'd data.tar holding `usr/bin/hello`.
    fn make_deb(path: &Path) {
        let mut tar_bytes = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut tar_bytes, flate2::Compression::default());
            let mut tar = tar::Builder::new(gz);
            for dir in ["./", "./usr/", "./usr/bin/"] {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Directory);
                h.set_mode(0o755);
                h.set_size(0);
                h.set_cksum();
                tar.append_data(&mut h, dir, io::empty()).unwrap();
            }
            let body = b"#!/bin/sh\necho hello\n";
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o755);
            h.set_size(body.len() as u64);
            h.set_cksum();
            tar.append_data(&mut h, "./usr/bin/hello", &body[..]).unwrap();
            tar.into_inner().unwrap().finish().unwrap();
        }
        let mut ar = ar::Builder::new(File::create(path).unwrap());
        for (name, data) in [
            ("debian-binary", b"2.0\n".to_vec()),
            ("data.tar.gz", tar_bytes),
        ] {
            let header = ar::Header::new(name.as_bytes().to_vec(), data.len() as u64);
            ar.append(&header, &data[..]).unwrap();
        }
    }

    #[test]
    fn extracts_deb_and_removes_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let deb = dir.path().join("hello.deb");
        make_deb(&deb);

        let apt = apt_with("", dir.path());
        let root = &apt.config().root;
        let files = extract_deb(&deb, root).unwrap();
        assert_eq!(
            files,
            [PathBuf::from("usr"), PathBuf::from("usr/bin"), PathBuf::from("usr/bin/hello")]
        );
        assert_eq!(
            fs::read_to_string(root.join("usr/bin/hello")).unwrap(),
            "#!/bin/sh\necho hello\n"
        );

        let mut db = Database::default();
        db.packages.insert("hello".into(), InstalledPackage { version: "1".into(), files });
        apt.save_db(&db).unwrap();
        apt.remove("hello").unwrap();
        assert!(!root.join("usr").exists());
        assert!(apt.installed().unwrap().is_empty());
    }

    #[test]
    fn hashes_like_sha256sum() {
        assert_eq!(
            sha256_of(&b"abc"[..]).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
