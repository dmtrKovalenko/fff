use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::{env, fs, io};

const VERSION: &str = "16.0.0";
const SHA256: &str = "bc0622e53bb9c097500ebbd2db7f00e4ec332cd1a2432cad3f127ee21655f41b";

fn main() -> io::Result<()> {
    let package = format!("ripgrep-{VERSION}");
    let archive = format!("vendor/{package}.crate");
    println!("cargo:rerun-if-changed={archive}");
    println!("cargo:rustc-env=RG_VERSION={VERSION}");
    let bytes = fs::read(archive)?;
    assert_eq!(
        format!("{:x}", Sha256::digest(&bytes)),
        SHA256,
        "unexpected ripgrep archive"
    );

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    for entry in tar::Archive::new(GzDecoder::new(&bytes[..])).entries()? {
        let mut entry = entry?;
        let path = entry.path()?;
        let path = path.strip_prefix(&package).unwrap();
        if path == Path::new(".cargo_vcs_info.json") {
            let info: serde_json::Value = serde_json::from_reader(entry)?;
            let revision = info["git"]["sha1"].as_str().unwrap();
            println!("cargo:rustc-env=RIPGREP_BUILD_GIT_HASH={:.10}", revision);
        } else if path.starts_with("crates/core") || path.starts_with("tests") {
            let dest = out.join(path);
            fs::create_dir_all(dest.parent().unwrap())?;
            entry.unpack(dest)?;
        }
    }

    println!("cargo:rerun-if-changed=vendor/fff.patch");
    let patches = fs::read_to_string("vendor/fff.patch")?.replace("\r\n", "\n");
    for diff in patches.split("diff --git ").skip(1) {
        let (_, body) = diff.split_once('\n').unwrap();
        let patch = diffy::Patch::from_str(body).expect("invalid ripgrep patch");
        let path = out.join(patch.original().unwrap());
        let updated = diffy::apply(&fs::read_to_string(&path)?, &patch)
            .expect("ripgrep patch does not apply");
        fs::write(path, updated)?;
    }
    fs::write(
        out.join("entry.rs"),
        r#"#[allow(clippy::all)]
#[path = "crates/core/main.rs"]
mod upstream;"#,
    )
}
