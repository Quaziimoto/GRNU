//! Stripped-down DNF backend: reads `repodata/` (repomd.xml, primary.xml) and unpacks `.rpm` files.
//!
//! Downloads a Fedora package list, works out dependencies, downloads `.rpm`
//! files, checks their checksums and unpacks them into an install root.
//!
//! ```no_run
//! let mut dnf = dnf::Dnf::new(dnf::Config::default());
//! dnf.update()?;                 // like `dnf makecache`
//! dnf.install(&["jq"])?;         // like `dnf install jq`
//! dnf.remove("jq")?;             // like `dnf remove jq`
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Not supported yet (this is the "stripped-down" part):
//! - GPG verification of the repo or the `.rpm`s (HTTPS is the only protection on the package list)
//! - version requirements in dependencies, e.g. the `>= 2.34` in `glibc >= 2.34`
//! - rich dependencies other than plain `(a or b)` / `(a and b)`; `if`, `unless`,
//!   `with` and nested ones are skipped
//! - weak dependencies (`Recommends`, `Suggests`), like `install_weak_deps=False`
//! - scriptlets (`%pre`, `%post`, ...) inside the `.rpm`
//! - file dependencies on paths that are only in `filelists.xml`, not `primary.xml`
//! - more than one version of the same package in a repo (the last one listed wins)
//! - payloads compressed with bzip2, and the "large file" cpio format (`07070X`)

use quick_xml::events::{BytesStart, Event};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Which repo to use and where to put things.
#[derive(Debug, Clone)]
pub struct Config {
    /// The folder holding `repodata/`, e.g.
    /// `https://dl.fedoraproject.org/pub/fedora/linux/releases/45/Everything/x86_64/os`
    pub mirror: String,
    /// e.g. `x86_64` or `aarch64`. `noarch` packages are always included.
    pub arch: String,
    /// Where package files are unpacked.
    pub root: PathBuf,
    /// Where the package list, downloaded `.rpm`s and the installed database live.
    pub state: PathBuf,
}

impl Default for Config {
    /// Fedora 45, installing into `~/.grnupkg/dnf/root`.
    fn default() -> Self {
        let base = home_dir().join(".grnupkg").join("dnf");
        Config {
            mirror: "https://dl.fedoraproject.org/pub/fedora/linux/releases/45/Everything/x86_64/os"
                .into(),
            arch: "x86_64".into(),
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

/// One `<package>` from the repo's `primary.xml`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Package {
    pub name: String,
    /// `version-release`, with `epoch:` in front when the epoch isn't 0.
    pub version: String,
    pub arch: String,
    /// The one-line summary.
    pub description: String,
    /// `Requires`. Every inner list must be satisfied by any one of its
    /// alternatives (from rich dependencies like `(a or b)`).
    pub depends: Vec<Vec<String>>,
    /// Capabilities this package provides, e.g. `libjq.so.1()(64bit)`.
    pub provides: Vec<String>,
    /// File paths listed for this package in `primary.xml`. Only the common
    /// ones (`/usr/bin/...`, `/etc/...`) are listed there.
    pub files: Vec<String>,
    /// Path of the `.rpm` relative to the mirror (or to `base_url` when set).
    pub filename: String,
    /// Some repos keep packages somewhere other than the mirror (`xml:base`).
    pub base_url: Option<String>,
    /// e.g. `sha256`
    pub checksum_type: String,
    pub checksum: String,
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

/// The `primary.xml` compressions we can read, in the order `load` looks for them.
const LIST_EXTENSIONS: [&str; 4] = ["zst", "xz", "gz", "xml"];

pub struct Dnf {
    config: Config,
    http: reqwest::blocking::Client,
    packages: HashMap<String, Package>,
    /// capability or file path -> package names, best candidate first
    providers: HashMap<String, Vec<String>>,
}

impl Dnf {
    /// Creates a backend with an empty package list. Call [`Dnf::update`]
    /// (download a fresh list) or [`Dnf::load`] (use the saved one) next.
    pub fn new(config: Config) -> Self {
        let http = reqwest::blocking::Client::builder()
            .user_agent("grnupkg")
            .connect_timeout(Duration::from_secs(30))
            .timeout(None) // large .rpms can take longer than the 30s default
            .build()
            .expect("couldn't build HTTP client");
        Dnf { config, http, packages: HashMap::new(), providers: HashMap::new() }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Downloads a fresh package list and loads it (like `dnf makecache`).
    pub fn update(&mut self) -> Result<()> {
        let mirror = self.config.mirror.trim_end_matches('/').to_string();
        let repomd = self.get(&format!("{mirror}/repodata/repomd.xml"))?.text()?;
        let primary = parse_repomd(&repomd)?;

        let ext = LIST_EXTENSIONS
            .iter()
            .find(|ext| primary.href.ends_with(&format!(".{ext}")))
            .ok_or_else(|| format!("don't know how to read {}", primary.href))?;
        let dir = self.lists_dir();
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("primary.{ext}"));
        self.download_checked(&format!("{mirror}/{}", primary.href), &path, &primary.checksum_type, &primary.checksum)?;
        // Drop lists in other formats so `load` can't pick up an old one.
        for other in LIST_EXTENSIONS.iter().filter(|e| *e != ext) {
            let _ = fs::remove_file(dir.join(format!("primary.{other}")));
        }
        self.load()
    }

    /// Loads the package list saved by the last [`Dnf::update`].
    pub fn load(&mut self) -> Result<()> {
        let dir = self.lists_dir();
        let path = LIST_EXTENSIONS
            .iter()
            .map(|ext| dir.join(format!("primary.{ext}")))
            .find(|p| p.exists())
            .ok_or_else(|| format!("no package list in {}; run update first", dir.display()))?;
        let file = File::open(&path)?;
        let reader: Box<dyn Read> = match path.extension().and_then(|e| e.to_str()) {
            Some("zst") => Box::new(zstd::Decoder::new(file)?),
            Some("xz") => Box::new(xz2::read::XzDecoder::new(file)),
            Some("gz") => Box::new(flate2::read::GzDecoder::new(file)),
            _ => Box::new(file),
        };
        let packages = parse_primary(BufReader::new(reader), &self.config.arch)?;
        self.load_packages(packages);
        Ok(())
    }

    fn load_packages(&mut self, packages: Vec<Package>) {
        self.packages.clear();
        self.providers.clear();
        for pkg in packages {
            for cap in pkg.provides.iter().chain(&pkg.files) {
                self.providers.entry(cap.clone()).or_default().push(pkg.name.clone());
            }
            self.packages.insert(pkg.name.clone(), pkg);
        }
        // When several packages provide something, prefer the one with the
        // shortest name: `glibc-minimal-langpack` over `glibc-all-langpacks`,
        // `bash` over `busybox`. Real dnf is smarter about this.
        for names in self.providers.values_mut() {
            names.sort_by(|a, b| (a.len(), a).cmp(&(b.len(), b)));
            names.dedup();
        }
    }

    fn lists_dir(&self) -> PathBuf {
        self.config.state.join("lists")
    }

    /// Packages whose name or summary contains `query` (case-insensitive).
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

    /// Looks up a package by name, or by a capability or file it provides.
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
        // `seen` also stops dependency cycles, which are common in Fedora
        // (glibc <-> glibc-common, for one).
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
                format!("{} needs {}, which isn't in the repo", pkg.name, group.join(" or "))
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
            let rpm = self.download(pkg)?;
            let files = extract_rpm(&rpm, &self.config.root)?;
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

    /// Downloads a package's `.rpm` into the cache and checks its checksum.
    /// Reuses an already-downloaded file if its checksum matches.
    pub fn download(&self, pkg: &Package) -> Result<PathBuf> {
        // Only the last part of the location, so a bad entry can't write outside the cache.
        let file_name = Path::new(&pkg.filename)
            .file_name()
            .ok_or_else(|| format!("{} has no location", pkg.name))?;
        let dir = self.config.state.join("archives");
        fs::create_dir_all(&dir)?;
        let path = dir.join(file_name);

        if path.exists() {
            let mut hasher = Hasher::new(&pkg.checksum_type)?;
            io::copy(&mut File::open(&path)?, &mut hasher)?;
            if hasher.hex().eq_ignore_ascii_case(&pkg.checksum) {
                return Ok(path);
            }
        }
        let base = pkg.base_url.as_deref().unwrap_or(&self.config.mirror);
        let url = format!("{}/{}", base.trim_end_matches('/'), pkg.filename);
        self.download_checked(&url, &path, &pkg.checksum_type, &pkg.checksum)
            .map_err(|e| format!("{}: {e}", pkg.name))?;
        Ok(path)
    }

    /// Downloads `url` to `path`, failing (and keeping nothing) if the
    /// checksum doesn't match.
    fn download_checked(&self, url: &str, path: &Path, kind: &str, expected: &str) -> Result<()> {
        let tmp = path.with_extension("part");
        let mut out = HashingWriter { inner: BufWriter::new(File::create(&tmp)?), hasher: Hasher::new(kind)? };
        io::copy(&mut self.get(url)?, &mut out)?;
        let HashingWriter { mut inner, hasher } = out;
        inner.flush()?;
        drop(inner); // close the file before renaming (needed on Windows)
        let got = hasher.hex();

        if !got.eq_ignore_ascii_case(expected) {
            fs::remove_file(&tmp).ok();
            return Err(format!("checksum mismatch for {url}: expected {expected}, got {got}").into());
        }
        fs::rename(&tmp, path)?;
        Ok(())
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

    /// A command that runs an installed program.
    ///
    /// Fedora keeps its C library in `usr/lib64` next to every other library,
    /// so pointing the host's loader at that folder would mix two C libraries.
    /// Instead the program is started through the root's own loader
    /// (`ld-linux-*.so`), which then only loads libraries from the root.
    pub fn command(&self, program: &str) -> Result<Command> {
        let root = &self.config.root;
        let path = ["usr/bin", "bin", "usr/sbin", "sbin"]
            .iter()
            .map(|dir| root.join(dir).join(program))
            .find(|p| p.exists())
            .ok_or_else(|| format!("{program} isn't installed in {}", root.display()))?;

        let (loader, lib_dirs) = match self.config.arch.as_str() {
            "x86_64" => ("usr/lib64/ld-linux-x86-64.so.2", ["usr/lib64", "usr/lib"]),
            "aarch64" => ("usr/lib/ld-linux-aarch64.so.1", ["usr/lib64", "usr/lib"]),
            "i686" => ("usr/lib/ld-linux.so.2", ["usr/lib", "usr/lib"]),
            other => return Err(format!("don't know the loader for {other}").into()),
        };
        let loader = root.join(loader);
        let is_script = File::open(&path)
            .and_then(|mut f| {
                let mut magic = [0u8; 2];
                f.read_exact(&mut magic).map(|_| magic == *b"#!")
            })
            .unwrap_or(false);

        if loader.exists() && !is_script {
            let lib_path: Vec<String> =
                lib_dirs.iter().map(|d| root.join(d).to_string_lossy().into_owned()).collect();
            let mut cmd = Command::new(loader);
            cmd.arg("--library-path").arg(lib_path.join(":")).arg(&path);
            Ok(cmd)
        } else {
            // No glibc in the root (or a script): use the host's loader.
            Ok(Command::new(path))
        }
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

/// Where `repomd.xml` says the primary package list is.
#[derive(Debug, Clone, PartialEq)]
pub struct RepoFile {
    pub href: String,
    pub checksum_type: String,
    pub checksum: String,
}

/// Finds the `<data type="primary">` entry in `repomd.xml`.
pub fn parse_repomd(xml: &str) -> Result<RepoFile> {
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut in_primary = false;
    let mut in_checksum = false;
    let mut file = RepoFile { href: String::new(), checksum_type: String::new(), checksum: String::new() };
    loop {
        match reader.read_event()? {
            Event::Start(e) | Event::Empty(e) => match e.local_name().as_ref() {
                "data" => in_primary = attr(&e, "type")?.as_deref() == Some("primary"),
                "checksum" if in_primary => {
                    in_checksum = true;
                    file.checksum_type = attr(&e, "type")?.unwrap_or_default();
                }
                "location" if in_primary => file.href = attr(&e, "href")?.unwrap_or_default(),
                _ => {}
            },
            Event::Text(t) if in_checksum => file.checksum.push_str(t.trim()),
            Event::End(e) => match e.local_name().as_ref() {
                "checksum" => in_checksum = false,
                "data" if in_primary => break,
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
    }
    if file.href.is_empty() || file.checksum.is_empty() {
        return Err("repomd.xml has no primary package list".into());
    }
    Ok(file)
}

/// The elements of `primary.xml` whose text we keep.
#[derive(Clone, Copy, PartialEq)]
enum TextField {
    Name,
    Arch,
    Checksum,
    Summary,
    File,
}

#[derive(Clone, Copy, PartialEq)]
enum DepList {
    Provides,
    Requires,
    Other,
}

/// Parses `primary.xml`, keeping packages built for `arch` or `noarch`.
pub fn parse_primary(input: impl BufRead, arch: &str) -> Result<Vec<Package>> {
    let mut reader = quick_xml::Reader::from_reader(input);
    let mut buf = Vec::new();
    let mut out = Vec::new();

    let mut pkg: Option<Package> = None;
    let mut field: Option<TextField> = None;
    let mut text = String::new();
    let mut list: Option<DepList> = None;

    loop {
        let event = reader.read_event_into(&mut buf)?;
        match &event {
            Event::Start(e) | Event::Empty(e) => {
                let Some(p) = pkg.as_mut() else {
                    if e.local_name().as_ref() == "package" && matches!(event, Event::Start(_)) {
                        pkg = Some(Package::default());
                    }
                    buf.clear();
                    continue;
                };
                let is_start = matches!(event, Event::Start(_));
                match e.local_name().as_ref() {
                    "name" if is_start => field = Some(TextField::Name),
                    "arch" if is_start => field = Some(TextField::Arch),
                    "summary" if is_start => field = Some(TextField::Summary),
                    "file" if is_start => field = Some(TextField::File),
                    "checksum" => {
                        p.checksum_type = attr(e, "type")?.unwrap_or_default();
                        if is_start {
                            field = Some(TextField::Checksum);
                        }
                    }
                    "version" => {
                        let epoch = attr(e, "epoch")?.unwrap_or_default();
                        let ver = attr(e, "ver")?.unwrap_or_default();
                        let rel = attr(e, "rel")?.unwrap_or_default();
                        p.version = if epoch.is_empty() || epoch == "0" {
                            format!("{ver}-{rel}")
                        } else {
                            format!("{epoch}:{ver}-{rel}")
                        };
                    }
                    "location" => {
                        p.filename = attr(e, "href")?.unwrap_or_default();
                        p.base_url = attr(e, "base")?.filter(|b| !b.is_empty());
                    }
                    "provides" if is_start => list = Some(DepList::Provides),
                    "requires" if is_start => list = Some(DepList::Requires),
                    // conflicts, obsoletes, recommends, suggests, ...
                    "conflicts" | "obsoletes" | "recommends" | "suggests" | "supplements"
                    | "enhances" | "enhanced"
                        if is_start =>
                    {
                        list = Some(DepList::Other)
                    }
                    "entry" => {
                        let name = attr(e, "name")?.unwrap_or_default();
                        match list {
                            Some(DepList::Provides) if !name.is_empty() => p.provides.push(name),
                            Some(DepList::Requires) => p.depends.extend(parse_requirement(&name)),
                            _ => {}
                        }
                    }
                    _ => {}
                }
                if field.is_some() && is_start {
                    text.clear();
                }
            }
            Event::Text(t) if field.is_some() => text.push_str(t),
            Event::CData(t) if field.is_some() => text.push_str(t),
            Event::GeneralRef(r) if field.is_some() => {
                if let Some(ch) = r.resolve_char_ref()? {
                    text.push(ch);
                } else if let Some(s) = quick_xml::escape::resolve_xml_entity(r) {
                    text.push_str(s);
                }
            }
            Event::End(e) => {
                let name = e.local_name();
                match (name.as_ref(), pkg.as_mut()) {
                    ("package", Some(_)) => {
                        let p = pkg.take().unwrap();
                        if (p.arch == arch || p.arch == "noarch") && !p.name.is_empty() && !p.filename.is_empty() {
                            out.push(p);
                        }
                    }
                    ("provides" | "requires" | "conflicts" | "obsoletes" | "recommends" | "suggests"
                    | "supplements" | "enhances" | "enhanced", _) => list = None,
                    (_, Some(p)) if field.is_some() => {
                        let value = text.trim().to_string();
                        match field.take().unwrap() {
                            TextField::Name => p.name = value,
                            TextField::Arch => p.arch = value,
                            TextField::Checksum => p.checksum = value,
                            TextField::Summary => p.description = value,
                            TextField::File => p.files.push(value),
                        }
                    }
                    _ => {}
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    Ok(out)
}

/// Reads an attribute by local name (so `xml:base` is `base`).
fn attr(e: &BytesStart, name: &str) -> Result<Option<String>> {
    for a in e.attributes() {
        let a = a?;
        if a.key.local_name().as_ref() == name {
            return Ok(Some(a.normalized_value(quick_xml::XmlVersion::Implicit1_0)?.into_owned()));
        }
    }
    Ok(None)
}

/// Turns one `Requires` name into dependency groups.
///
/// - `libc.so.6()(64bit)` -> `[[libc.so.6()(64bit)]]`
/// - `(a or b >= 2)` -> `[[a, b]]`
/// - `(a and b)` -> `[[a], [b]]`
/// - `rpmlib(...)` (a feature of rpm itself) and conditional or nested rich
///   dependencies -> nothing
pub fn parse_requirement(name: &str) -> Vec<Vec<String>> {
    let name = name.trim();
    if name.is_empty() || name.starts_with("rpmlib(") {
        return vec![];
    }
    let Some(inner) = name.strip_prefix('(').and_then(|n| n.strip_suffix(')')) else {
        return vec![vec![name.to_string()]];
    };
    // A nested expression starts with " (": capabilities like
    // `libfoo.so()(64bit)` never have a space before their parentheses.
    let words: Vec<&str> = inner.split_whitespace().collect();
    let conditional = ["if", "else", "unless", "with", "without"];
    if inner.contains(" (") || inner.starts_with('(') || words.iter().any(|w| conditional.contains(w)) {
        return vec![];
    }
    // First word of each operand: drops version comparisons like `>= 2`.
    let first_word = |s: &str| s.split_whitespace().next().map(str::to_string);
    if words.contains(&"and") {
        inner.split(" and ").filter_map(first_word).map(|n| vec![n]).collect()
    } else {
        let alts: Vec<String> = inner.split(" or ").filter_map(first_word).collect();
        if alts.is_empty() { vec![] } else { vec![alts] }
    }
}

/// Signature/header store entry: one tag's location in the store.
struct HeaderEntry {
    tag: u32,
    kind: u32,
    offset: u32,
}

/// An RPM header (the signature header and the main header use the same format).
struct Header {
    entries: Vec<HeaderEntry>,
    store: Vec<u8>,
}

const RPMTAG_PAYLOADFORMAT: u32 = 1124;
const RPMTAG_PAYLOADCOMPRESSOR: u32 = 1125;
const RPM_STRING_TYPE: u32 = 6;

impl Header {
    fn read(r: &mut impl Read) -> Result<Header> {
        let mut intro = [0u8; 16];
        r.read_exact(&mut intro)?;
        if intro[..4] != [0x8e, 0xad, 0xe8, 0x01] {
            return Err("bad RPM header magic".into());
        }
        let be = |i: usize| u32::from_be_bytes(intro[i..i + 4].try_into().unwrap());
        let (count, size) = (be(8), be(12));
        // Sanity limits so a corrupt file can't make us allocate gigabytes.
        if count > 100_000 || size > 256 << 20 {
            return Err("RPM header is too large".into());
        }
        let mut index = vec![0u8; count as usize * 16];
        r.read_exact(&mut index)?;
        let mut store = vec![0u8; size as usize];
        r.read_exact(&mut store)?;
        let entries = index
            .chunks_exact(16)
            .map(|c| {
                let be = |i: usize| u32::from_be_bytes(c[i..i + 4].try_into().unwrap());
                HeaderEntry { tag: be(0), kind: be(4), offset: be(8) }
            })
            .collect();
        Ok(Header { entries, store })
    }

    /// Bytes the header took up in the file.
    fn len(&self) -> usize {
        16 + self.entries.len() * 16 + self.store.len()
    }

    fn string(&self, tag: u32) -> Option<String> {
        let e = self.entries.iter().find(|e| e.tag == tag && e.kind == RPM_STRING_TYPE)?;
        let bytes = self.store.get(e.offset as usize..)?;
        let end = bytes.iter().position(|&b| b == 0)?;
        Some(String::from_utf8_lossy(&bytes[..end]).into_owned())
    }
}

/// Unpacks the payload of an `.rpm` into `root`.
/// Returns every path written, relative to `root`.
pub fn extract_rpm(rpm: &Path, root: &Path) -> Result<Vec<PathBuf>> {
    let mut r = BufReader::new(File::open(rpm)?);
    let mut lead = [0u8; 96];
    r.read_exact(&mut lead)?;
    if lead[..4] != [0xed, 0xab, 0xee, 0xdb] {
        return Err(format!("{} is not an .rpm", rpm.display()).into());
    }
    // The signature header is padded to a multiple of 8 bytes; the main header isn't.
    let signature = Header::read(&mut r)?;
    let padding = (8 - signature.len() % 8) % 8;
    io::copy(&mut (&mut r).take(padding as u64), &mut io::sink())?;
    let header = Header::read(&mut r)?;

    let format = header.string(RPMTAG_PAYLOADFORMAT).unwrap_or_else(|| "cpio".into());
    if format != "cpio" {
        return Err(format!("{}: unsupported payload format {format}", rpm.display()).into());
    }
    let compressor = header.string(RPMTAG_PAYLOADCOMPRESSOR).unwrap_or_else(|| "gzip".into());
    let payload: Box<dyn Read> = match compressor.as_str() {
        "gzip" => Box::new(flate2::read::GzDecoder::new(r)),
        "xz" => Box::new(xz2::read::XzDecoder::new(r)),
        "lzma" => Box::new(xz2::read::XzDecoder::new_stream(
            r,
            xz2::stream::Stream::new_lzma_decoder(u64::MAX)?,
        )),
        "zstd" => Box::new(zstd::Decoder::new(r)?),
        other => return Err(format!("{}: unsupported compression {other}", rpm.display()).into()),
    };
    extract_cpio(payload, root).map_err(|e| format!("{}: {e}", rpm.display()).into())
}

const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;

/// Unpacks a "newc" cpio archive (what rpm uses) into `root`.
/// Returns every path written, relative to `root`.
pub fn extract_cpio(mut r: impl Read, root: &Path) -> Result<Vec<PathBuf>> {
    fs::create_dir_all(root)?;
    let root_canon = root.canonicalize()?;
    let mut files = Vec::new();
    let mut pos: u64 = 0; // bytes read so far, for the 4-byte alignment
    // Hard links: every entry but the last of a set has no data. The paths
    // waiting for data, by inode.
    let mut waiting: HashMap<u32, Vec<PathBuf>> = HashMap::new();

    loop {
        let mut hdr = [0u8; 110];
        r.read_exact(&mut hdr)?;
        pos += 110;
        if &hdr[..6] != b"070701" && &hdr[..6] != b"070702" {
            return Err(format!("unsupported cpio format {:?}", String::from_utf8_lossy(&hdr[..6])).into());
        }
        let field = |i: usize| -> Result<u32> {
            let s = std::str::from_utf8(&hdr[6 + i * 8..14 + i * 8])?;
            Ok(u32::from_str_radix(s, 16)?)
        };
        let (ino, mode, nlink, size, name_size) = (field(0)?, field(1)?, field(4)?, field(6)?, field(11)?);

        let mut name = vec![0u8; name_size as usize];
        r.read_exact(&mut name)?;
        pos += name_size as u64;
        let pad = pad4(pos);
        skip(&mut r, &mut pos, pad)?;
        let name = String::from_utf8_lossy(&name).trim_end_matches('\0').to_string();
        if name == "TRAILER!!!" {
            break;
        }

        let path = Path::new(&name);
        if path.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(format!("refusing to unpack {name}: it leaves the install root").into());
        }
        // "./usr/bin/jq" -> "usr/bin/jq"
        let rel: PathBuf = path.components().filter(|c| matches!(c, Component::Normal(_))).collect();
        let size = size as u64;
        if rel.as_os_str().is_empty() {
            let n = size + pad4(pos + size);
            skip(&mut r, &mut pos, n)?;
            continue;
        }
        let dest = checked_dest(root, &root_canon, &rel)?;

        let written = match mode & S_IFMT {
            S_IFDIR => {
                fs::create_dir_all(&dest)?;
                true
            }
            S_IFREG => {
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)?;
                }
                remove_existing(&dest)?;
                let mut out = File::create(&dest)?;
                io::copy(&mut (&mut r).take(size), &mut out)?;
                pos += size;
                drop(out);
                set_mode(&dest, mode)?;
                if nlink > 1 {
                    if size == 0 {
                        waiting.entry(ino).or_default().push(dest.clone());
                    } else {
                        // Copies rather than hard links: simpler, and works everywhere.
                        for other in waiting.remove(&ino).unwrap_or_default() {
                            remove_existing(&other)?;
                            fs::copy(&dest, &other)?;
                        }
                    }
                }
                true
            }
            S_IFLNK => {
                let mut target = vec![0u8; size as usize];
                r.read_exact(&mut target)?;
                pos += size;
                let target = String::from_utf8_lossy(&target).into_owned();
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)?;
                }
                make_symlink(&target, &dest)?
            }
            _ => {
                // Device files, FIFOs, ...: nothing useful to unpack without root.
                skip(&mut r, &mut pos, size)?;
                false
            }
        };
        let pad = pad4(pos);
        skip(&mut r, &mut pos, pad)?;
        if written {
            files.push(rel);
        }
    }
    Ok(files)
}

/// `root/rel`, after checking that no symlink already in the root
/// redirects it somewhere outside the root.
fn checked_dest(root: &Path, root_canon: &Path, rel: &Path) -> Result<PathBuf> {
    let dest = root.join(rel);
    let mut existing = dest.parent().unwrap_or(root);
    while !existing.exists() {
        existing = existing.parent().unwrap_or(root);
    }
    if !existing.canonicalize()?.starts_with(root_canon) {
        return Err(format!("refusing to unpack {}: a symlink points outside the install root", rel.display()).into());
    }
    Ok(dest)
}

/// Removes a file or symlink (not a directory) at `path`, if there is one,
/// so writing there can't follow an old symlink or hit a read-only file.
fn remove_existing(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_dir() => fs::remove_file(path),
        _ => Ok(()),
    }
}

fn pad4(pos: u64) -> u64 {
    (4 - pos % 4) % 4
}

fn skip(r: &mut impl Read, pos: &mut u64, n: u64) -> io::Result<()> {
    let copied = io::copy(&mut r.take(n), &mut io::sink())?;
    *pos += copied;
    if copied < n {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// Returns whether the link was made.
#[cfg(unix)]
fn make_symlink(target: &str, dest: &Path) -> io::Result<bool> {
    remove_existing(dest)?;
    std::os::unix::fs::symlink(target, dest)?;
    Ok(true)
}

/// Symlinks need special rights on Windows, and these point at Linux paths
/// anyway, so they're skipped.
#[cfg(not(unix))]
fn make_symlink(_target: &str, _dest: &Path) -> io::Result<bool> {
    Ok(false)
}

enum Hasher {
    Sha256(Sha256),
    Sha512(Sha512),
}

impl Hasher {
    fn new(kind: &str) -> Result<Hasher> {
        match kind {
            "sha256" => Ok(Hasher::Sha256(Sha256::new())),
            "sha512" => Ok(Hasher::Sha512(Sha512::new())),
            other => Err(format!("unsupported checksum type {other:?}").into()),
        }
    }

    fn hex(self) -> String {
        match self {
            Hasher::Sha256(h) => hex(&h.finalize()),
            Hasher::Sha512(h) => hex(&h.finalize()),
        }
    }
}

impl Write for Hasher {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Hasher::Sha256(h) => h.update(buf),
            Hasher::Sha512(h) => h.update(buf),
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct HashingWriter<W> {
    inner: W,
    hasher: Hasher,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.write_all(&buf[..n])?;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPOMD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<repomd xmlns="http://linux.duke.edu/metadata/repo" xmlns:rpm="http://linux.duke.edu/metadata/rpm">
  <revision>1</revision>
  <data type="filelists">
    <checksum type="sha256">ffff</checksum>
    <location href="repodata/ffff-filelists.xml.zst"/>
  </data>
  <data type="primary">
    <checksum type="sha256">abcd</checksum>
    <open-checksum type="sha256">9999</open-checksum>
    <location href="repodata/abcd-primary.xml.zst"/>
  </data>
</repomd>"#;

    const PRIMARY: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<metadata xmlns="http://linux.duke.edu/metadata/common" xmlns:rpm="http://linux.duke.edu/metadata/rpm" packages="5">
<package type="rpm">
  <name>jq</name>
  <arch>x86_64</arch>
  <version epoch="0" ver="1.7.1" rel="4.fc45"/>
  <checksum type="sha256" pkgid="YES">aaaa</checksum>
  <summary>Command-line JSON processor &amp; more</summary>
  <description>long text</description>
  <location href="Packages/j/jq-1.7.1-4.fc45.x86_64.rpm"/>
  <format>
    <rpm:license>MIT</rpm:license>
    <rpm:provides>
      <rpm:entry name="jq" flags="EQ" epoch="0" ver="1.7.1" rel="4.fc45"/>
    </rpm:provides>
    <rpm:requires>
      <rpm:entry name="libc.so.6()(64bit)"/>
      <rpm:entry name="libjq.so.1()(64bit)"/>
      <rpm:entry name="rpmlib(CompressedFileNames)" flags="LE" epoch="0" ver="3.0.4" rel="1" pre="1"/>
    </rpm:requires>
    <rpm:recommends>
      <rpm:entry name="jq-docs"/>
    </rpm:recommends>
    <file>/usr/bin/jq</file>
  </format>
</package>
<package type="rpm">
  <name>jq-libs</name>
  <arch>x86_64</arch>
  <version epoch="2" ver="1.7.1" rel="4.fc45"/>
  <checksum type="sha256" pkgid="YES">bbbb</checksum>
  <summary>Library for jq</summary>
  <location xml:base="https://other.example/repo" href="Packages/j/jq-libs-1.7.1-4.fc45.x86_64.rpm"/>
  <format>
    <rpm:provides><rpm:entry name="libjq.so.1()(64bit)"/></rpm:provides>
    <rpm:requires>
      <rpm:entry name="libc.so.6()(64bit)"/>
      <rpm:entry name="(oniguruma or oniguruma-compat)"/>
    </rpm:requires>
  </format>
</package>
<package type="rpm">
  <name>oniguruma</name>
  <arch>x86_64</arch>
  <version epoch="0" ver="6.9" rel="1"/>
  <checksum type="sha256" pkgid="YES">cccc</checksum>
  <summary>Regex library</summary>
  <location href="Packages/o/oniguruma-6.9-1.x86_64.rpm"/>
  <format><rpm:requires><rpm:entry name="/bin/sh"/></rpm:requires></format>
</package>
<package type="rpm">
  <name>glibc</name>
  <arch>x86_64</arch>
  <version epoch="0" ver="2.42" rel="1"/>
  <checksum type="sha256" pkgid="YES">dddd</checksum>
  <summary>The GNU libc</summary>
  <location href="Packages/g/glibc-2.42-1.x86_64.rpm"/>
  <format>
    <rpm:provides><rpm:entry name="libc.so.6()(64bit)"/></rpm:provides>
    <rpm:requires><rpm:entry name="bash"/></rpm:requires>
  </format>
</package>
<package type="rpm">
  <name>bash</name>
  <arch>x86_64</arch>
  <version epoch="0" ver="5.3" rel="1"/>
  <checksum type="sha256" pkgid="YES">eeee</checksum>
  <summary>The GNU Bourne Again shell</summary>
  <location href="Packages/b/bash-5.3-1.x86_64.rpm"/>
  <format>
    <rpm:requires><rpm:entry name="libc.so.6()(64bit)"/></rpm:requires>
    <file>/bin/sh</file>
    <file>/usr/bin/bash</file>
  </format>
</package>
<package type="rpm">
  <name>jq</name>
  <arch>i686</arch>
  <version epoch="0" ver="1.7.1" rel="4.fc45"/>
  <checksum type="sha256" pkgid="YES">ffff</checksum>
  <summary>wrong arch</summary>
  <location href="Packages/j/jq-1.7.1-4.fc45.i686.rpm"/>
</package>
</metadata>"#;

    fn dnf_with(xml: &str, state: &Path) -> Dnf {
        let config = Config {
            root: state.join("root"),
            state: state.to_path_buf(),
            ..Config::default()
        };
        let mut dnf = Dnf::new(config);
        dnf.load_packages(parse_primary(xml.as_bytes(), "x86_64").unwrap());
        dnf
    }

    #[test]
    fn parses_repomd() {
        let f = parse_repomd(REPOMD).unwrap();
        assert_eq!(f.href, "repodata/abcd-primary.xml.zst");
        assert_eq!(f.checksum_type, "sha256");
        assert_eq!(f.checksum, "abcd");
    }

    #[test]
    fn parses_primary() {
        let pkgs = parse_primary(PRIMARY.as_bytes(), "x86_64").unwrap();
        assert_eq!(pkgs.len(), 5, "the i686 jq is left out");
        let jq = &pkgs[0];
        assert_eq!(jq.name, "jq");
        assert_eq!(jq.version, "1.7.1-4.fc45");
        assert_eq!(jq.arch, "x86_64");
        assert_eq!(jq.description, "Command-line JSON processor & more");
        assert_eq!(jq.depends, vec![vec!["libc.so.6()(64bit)"], vec!["libjq.so.1()(64bit)"]]);
        assert_eq!(jq.provides, vec!["jq"]);
        assert_eq!(jq.files, vec!["/usr/bin/jq"]);
        assert_eq!(jq.filename, "Packages/j/jq-1.7.1-4.fc45.x86_64.rpm");
        assert_eq!(jq.base_url, None);
        assert_eq!((jq.checksum_type.as_str(), jq.checksum.as_str()), ("sha256", "aaaa"));

        let libs = &pkgs[1];
        assert_eq!(libs.version, "2:1.7.1-4.fc45");
        assert_eq!(libs.base_url.as_deref(), Some("https://other.example/repo"));
        assert_eq!(libs.depends[1], vec!["oniguruma", "oniguruma-compat"]);
    }

    #[test]
    fn parses_rich_requirements() {
        assert_eq!(parse_requirement("bash"), vec![vec!["bash"]]);
        assert!(parse_requirement("rpmlib(PayloadIsZstd)").is_empty());
        assert_eq!(parse_requirement("(a or b >= 2)"), vec![vec!["a", "b"]]);
        assert_eq!(parse_requirement("(a and b)"), vec![vec!["a"], vec!["b"]]);
        assert_eq!(
            parse_requirement("(libfoo.so.1()(64bit) or bar)"),
            vec![vec!["libfoo.so.1()(64bit)", "bar"]]
        );
        assert!(parse_requirement("(a if b)").is_empty());
        assert!(parse_requirement("(a or (b and c))").is_empty());
    }

    #[test]
    fn resolves_dependencies_first() {
        let dir = tempfile::tempdir().unwrap();
        let dnf = dnf_with(PRIMARY, dir.path());
        let plan: Vec<_> = dnf.resolve(&["jq"]).unwrap().iter().map(|p| p.name.clone()).collect();
        // glibc <-> bash is a cycle; bash's file /bin/sh satisfies oniguruma.
        assert_eq!(plan, ["bash", "glibc", "oniguruma", "jq-libs", "jq"]);
    }

    #[test]
    fn resolve_skips_installed_and_finds_capabilities() {
        let dir = tempfile::tempdir().unwrap();
        let dnf = dnf_with(PRIMARY, dir.path());
        let mut db = Database::default();
        db.packages.insert("glibc".into(), InstalledPackage { version: "2.42-1".into(), files: vec![] });
        dnf.save_db(&db).unwrap();

        let plan: Vec<_> = dnf.resolve(&["bash"]).unwrap().iter().map(|p| p.name.clone()).collect();
        assert_eq!(plan, ["bash"]);
        assert_eq!(dnf.show("libjq.so.1()(64bit)").unwrap().name, "jq-libs");
        assert_eq!(dnf.show("/bin/sh").unwrap().name, "bash");
    }

    #[test]
    fn resolve_reports_missing_dependency() {
        let dir = tempfile::tempdir().unwrap();
        let xml = r#"<metadata><package type="rpm"><name>a</name><arch>noarch</arch>
            <location href="a.rpm"/><format><rpm:requires><rpm:entry name="ghost"/></rpm:requires></format>
            </package></metadata>"#;
        let dnf = dnf_with(xml, dir.path());
        let err = dnf.resolve(&["a"]).unwrap_err().to_string();
        assert!(err.contains("ghost"), "{err}");
    }

    #[test]
    fn search_matches_name_and_summary() {
        let dir = tempfile::tempdir().unwrap();
        let dnf = dnf_with(PRIMARY, dir.path());
        let names: Vec<_> = dnf.search("jq").iter().map(|p| p.name.clone()).collect();
        assert_eq!(names, ["jq", "jq-libs"]);
        let names: Vec<_> = dnf.search("SHELL").iter().map(|p| p.name.clone()).collect();
        assert_eq!(names, ["bash"]);
    }

    fn cpio_entry(out: &mut Vec<u8>, name: &str, mode: u32, ino: u32, nlink: u32, data: &[u8]) {
        let fields = [ino, mode, 0, 0, nlink, 0, data.len() as u32, 0, 0, 0, 0, name.len() as u32 + 1, 0];
        out.extend_from_slice(b"070701");
        for f in fields {
            out.extend_from_slice(format!("{f:08x}").as_bytes());
        }
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }

    /// A cpio archive holding `usr/bin/hello` (plus a hard link to it).
    fn make_cpio() -> Vec<u8> {
        let mut out = Vec::new();
        cpio_entry(&mut out, "./usr", S_IFDIR | 0o755, 1, 2, b"");
        cpio_entry(&mut out, "./usr/bin", S_IFDIR | 0o755, 2, 2, b"");
        cpio_entry(&mut out, "./usr/bin/hi", S_IFREG | 0o755, 3, 2, b"");
        cpio_entry(&mut out, "./usr/bin/hello", S_IFREG | 0o755, 3, 2, b"#!/bin/sh\necho hello\n");
        cpio_entry(&mut out, "TRAILER!!!", 0, 0, 1, b"");
        out
    }

    /// A minimal .rpm: lead, signature header (padded), main header naming
    /// the payload compressor, then a gzip'd cpio payload.
    fn make_rpm(path: &Path) {
        fn header(entries: &[(u32, &str)]) -> Vec<u8> {
            let mut index = Vec::new();
            let mut store = Vec::new();
            for (tag, value) in entries {
                for n in [*tag, RPM_STRING_TYPE, store.len() as u32, 1] {
                    index.extend_from_slice(&n.to_be_bytes());
                }
                store.extend_from_slice(value.as_bytes());
                store.push(0);
            }
            let mut out = vec![0x8e, 0xad, 0xe8, 0x01, 0, 0, 0, 0];
            out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
            out.extend_from_slice(&(store.len() as u32).to_be_bytes());
            out.extend(index);
            out.extend(store);
            out
        }
        let mut rpm = vec![0xed, 0xab, 0xee, 0xdb];
        rpm.resize(96, 0);
        let sig = header(&[(1000, "abc")]); // 16 + 16 + 4 = 36 bytes, padded to 40
        rpm.extend(&sig);
        rpm.resize(rpm.len() + (8 - sig.len() % 8) % 8, 0);
        rpm.extend(header(&[(RPMTAG_PAYLOADFORMAT, "cpio"), (RPMTAG_PAYLOADCOMPRESSOR, "gzip")]));
        let mut gz = flate2::write::GzEncoder::new(rpm, flate2::Compression::default());
        gz.write_all(&make_cpio()).unwrap();
        fs::write(path, gz.finish().unwrap()).unwrap();
    }

    #[test]
    fn extracts_rpm_and_removes_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let rpm = dir.path().join("hello.rpm");
        make_rpm(&rpm);

        let dnf = dnf_with("<metadata/>", dir.path());
        let root = &dnf.config().root;
        let files = extract_rpm(&rpm, root).unwrap();
        assert_eq!(
            files,
            [
                PathBuf::from("usr"),
                PathBuf::from("usr/bin"),
                PathBuf::from("usr/bin/hi"),
                PathBuf::from("usr/bin/hello")
            ]
        );
        assert_eq!(fs::read_to_string(root.join("usr/bin/hello")).unwrap(), "#!/bin/sh\necho hello\n");
        assert_eq!(fs::read_to_string(root.join("usr/bin/hi")).unwrap(), "#!/bin/sh\necho hello\n");

        let mut db = Database::default();
        db.packages.insert("hello".into(), InstalledPackage { version: "1".into(), files });
        dnf.save_db(&db).unwrap();
        dnf.remove("hello").unwrap();
        assert!(!root.join("usr").exists());
        assert!(dnf.installed().unwrap().is_empty());
    }

    #[test]
    fn cpio_refuses_parent_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let mut cpio = Vec::new();
        cpio_entry(&mut cpio, "../evil", S_IFREG | 0o644, 1, 1, b"x");
        cpio_entry(&mut cpio, "TRAILER!!!", 0, 0, 1, b"");
        let err = extract_cpio(&cpio[..], &dir.path().join("root")).unwrap_err().to_string();
        assert!(err.contains("leaves the install root"), "{err}");
        assert!(!dir.path().join("evil").exists());
    }

    #[cfg(unix)]
    #[test]
    fn cpio_refuses_writing_through_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let mut cpio = Vec::new();
        cpio_entry(&mut cpio, "./link", S_IFLNK | 0o777, 1, 1, outside.to_str().unwrap().as_bytes());
        cpio_entry(&mut cpio, "./link/file", S_IFREG | 0o644, 2, 1, b"x");
        cpio_entry(&mut cpio, "TRAILER!!!", 0, 0, 1, b"");
        let err = extract_cpio(&cpio[..], &dir.path().join("root")).unwrap_err().to_string();
        assert!(err.contains("outside the install root"), "{err}");
        assert!(!outside.join("file").exists());
    }

    #[test]
    fn hashes_like_sha256sum() {
        let mut h = Hasher::new("sha256").unwrap();
        h.write_all(b"abc").unwrap();
        assert_eq!(h.hex(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert!(Hasher::new("md5").is_err());
    }
}
