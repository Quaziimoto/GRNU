use serde::Deserialize;
use std::fs;

#[derive(Debug, Deserialize)]
struct Index {
    #[serde(rename = "package")]
    packages: Vec<Package>,
}

#[derive(Debug, Deserialize)]
struct Package {
    name: String,
    version: String,
    #[serde(default)]
    depends: Vec<String>,
    url: String,
    sha256: String,
}

fn main() {
    let text = fs::read_to_string("test-repo/index.toml")
        .expect("couldn't read index");
    let index: Index = toml::from_str(&text)
        .expect("index is malformed");

    println!("{:#?}", index);
}