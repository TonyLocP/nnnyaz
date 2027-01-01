//! `nnnyaz --update`: download the newest release archive for this platform,
//! verify its SHA-256 checksum, and replace the running binary.
//!
//! Downloads use `curl` (falling back to `wget`) and extraction uses `tar`, so
//! no HTTP or archive crate is needed, matching how the rest of the program
//! shells out to `ffmpeg`, `7z`, and friends. The release archive already
//! contains a directory `nnnyaz-<target>/` with the binary inside it.

use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

/// Base URL of the latest release's downloadable assets. GitHub redirects
/// `releases/latest` to the newest tagged release, so no API call and no JSON
/// parsing are needed.
const LATEST_DOWNLOAD: &str = "https://github.com/TonyLocP/nnnyaz/releases/latest/download";

/// What `--update` did.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// The newest release is the version already running.
    UpToDate(String),
    /// The binary was replaced with a newer release.
    Updated {
        from: String,
        to: String,
        path: PathBuf,
    },
}

/// The release asset target triple for this build, matching the names in
/// `.github/workflows/release.yml`. `None` on platforms without a release.
pub fn target_triple() -> Option<&'static str> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("x86_64-unknown-linux-gnu")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("aarch64-unknown-linux-gnu")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("x86_64-apple-darwin")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("aarch64-apple-darwin")
    } else {
        None
    }
}

/// Release archive name for a target triple: `nnnyaz-<target>.tar.gz`.
pub fn asset_name(target: &str) -> String {
    format!("nnnyaz-{target}.tar.gz")
}

/// Parse the first token of a `.sha256` file into a lowercase hex digest.
fn parse_checksum(text: &str) -> Option<String> {
    let first = text.split_whitespace().next()?;
    (first.len() == 64 && first.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| first.to_ascii_lowercase())
}

/// Compute the SHA-256 of a file with `sha256sum` (Linux) or `shasum -a 256`
/// (macOS), the same tools the release workflow uses.
fn sha256_file(path: &Path) -> Result<String, String> {
    let mut last_err = String::new();
    for (program, args) in [("sha256sum", &[][..]), ("shasum", &["-a", "256"][..])] {
        let output = match Command::new(program).args(args).arg(path).output() {
            Ok(output) => output,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                last_err = format!("cannot run {program}: {e}");
                continue;
            }
            Err(e) => return Err(format!("cannot run {program}: {e}")),
        };
        if !output.status.success() {
            last_err = format!(
                "{program} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            continue;
        }
        return parse_checksum(&String::from_utf8_lossy(&output.stdout))
            .ok_or_else(|| format!("{program} printed no SHA-256 digest"));
    }
    Err(last_err)
}

/// Download `url` to `dest` with `curl`, falling back to `wget`.
fn download(url: &str, dest: &Path) -> Result<(), String> {
    let curl = Command::new("curl")
        .args(["-fsSL", "--retry", "2", "-o"])
        .arg(dest)
        .arg(url)
        .output();
    match curl {
        Ok(output) if output.status.success() => return Ok(()),
        Ok(output) => {
            return Err(format!(
                "download failed ({}): {}",
                url,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot run curl: {e}")),
    }
    let wget = Command::new("wget")
        .args(["-q", "-O"])
        .arg(dest)
        .arg(url)
        .output()
        .map_err(|e| format!("cannot run curl or wget: {e}"))?;
    if wget.status.success() {
        Ok(())
    } else {
        Err(format!(
            "download failed ({url}): {}",
            String::from_utf8_lossy(&wget.stderr).trim()
        ))
    }
}

/// Print the version line of a binary (`nnnyaz X.Y.Z`).
fn binary_version(bin: &Path) -> Result<String, String> {
    let output = Command::new(bin)
        .arg("--version")
        .output()
        .map_err(|e| format!("cannot run downloaded binary: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "downloaded binary failed ({}): {}",
            bin.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    text.strip_prefix("nnnyaz ")
        .map(str::to_string)
        .ok_or_else(|| format!("unexpected --version output from downloaded binary: {text:?}"))
}

/// Extract the release archive and return the path of the `nnnyaz` binary in
/// it. The archive holds one top-level `nnnyaz-<target>/` directory.
fn extract_binary(archive: &Path, target: &str, work: &Path) -> Result<PathBuf, String> {
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(work)
        .status()
        .map_err(|e| format!("cannot run tar: {e}"))?;
    if !status.success() {
        return Err(format!("tar failed to extract {}", archive.display()));
    }
    let bin = work.join(format!("nnnyaz-{target}")).join("nnnyaz");
    if !bin.is_file() {
        return Err(format!(
            "archive did not contain {}",
            bin.strip_prefix(work).unwrap_or(&bin).display()
        ));
    }
    Ok(bin)
}

/// Put `new_bin` in place of `current` atomically: copy it to a sibling temp
/// file, make it executable, then rename it over the old binary. Renaming a
/// file over a running executable is allowed on Unix, so the running program
/// keeps working until it exits.
fn replace_binary(current: &Path, new_bin: &Path) -> io::Result<()> {
    let dir = current
        .parent()
        .ok_or_else(|| io::Error::other("cannot find the binary's directory"))?;
    let name = current
        .file_name()
        .ok_or_else(|| io::Error::other("cannot find the binary's name"))?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(".update-{}", std::process::id()));
    let tmp = dir.join(tmp_name);
    if let Err(e) = fs::copy(new_bin, &tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, current).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Download, verify, and install the newest release. Prints progress lines to
/// stdout so a slow download does not look stuck.
pub fn run() -> Result<Outcome, String> {
    let target = target_triple().ok_or_else(|| {
        "no prebuilt release exists for this platform; install with `cargo install --git https://github.com/TonyLocP/nnnyaz --force`".to_string()
    })?;
    let current_exe =
        std::env::current_exe().map_err(|e| format!("cannot locate the running binary: {e}"))?;
    let current_exe = fs::canonicalize(&current_exe).unwrap_or(current_exe);
    let current_version = env!("CARGO_PKG_VERSION").to_string();

    let asset = asset_name(target);
    let work = std::env::temp_dir().join(format!("nnnyaz-update-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work).map_err(|e| format!("cannot create {}: {e}", work.display()))?;
    let result = update_in(&work, target, &asset, &current_exe, &current_version);
    let _ = fs::remove_dir_all(&work);
    result
}

fn update_in(
    work: &Path,
    target: &str,
    asset: &str,
    current_exe: &Path,
    current_version: &str,
) -> Result<Outcome, String> {
    let base = format!("{LATEST_DOWNLOAD}/{asset}");
    let archive = work.join(asset);
    let checksum_file = work.join(format!("{asset}.sha256"));

    println!("downloading {asset}...");
    download(&base, &archive)?;
    download(&format!("{base}.sha256"), &checksum_file)?;

    let expected = fs::read_to_string(&checksum_file)
        .map_err(|e| format!("cannot read checksum file: {e}"))
        .and_then(|text| {
            parse_checksum(&text).ok_or_else(|| "checksum file is malformed".to_string())
        })?;
    let actual = sha256_file(&archive)?;
    if actual != expected {
        return Err(format!(
            "SHA-256 mismatch for {asset}: expected {expected}, got {actual}"
        ));
    }

    let new_bin = extract_binary(&archive, target, work)?;
    let new_version = binary_version(&new_bin)?;
    if new_version == current_version {
        return Ok(Outcome::UpToDate(current_version.to_string()));
    }
    replace_binary(current_exe, &new_bin).map_err(|e| {
        format!(
            "cannot replace {}: {e}; re-run with write permission to that directory, or install with `cargo install --git https://github.com/TonyLocP/nnnyaz --force`",
            current_exe.display()
        )
    })?;
    Ok(Outcome::Updated {
        from: current_version.to_string(),
        to: new_version,
        path: current_exe.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_names_match_the_release_workflow() {
        assert_eq!(
            asset_name("x86_64-unknown-linux-gnu"),
            "nnnyaz-x86_64-unknown-linux-gnu.tar.gz"
        );
        assert_eq!(
            asset_name("aarch64-apple-darwin"),
            "nnnyaz-aarch64-apple-darwin.tar.gz"
        );
    }

    #[test]
    fn parses_checksum_lines() {
        let hex = "a".repeat(64);
        assert_eq!(
            parse_checksum(&format!("{hex}  nnnyaz-x86_64-unknown-linux-gnu.tar.gz\n")),
            Some(hex.clone())
        );
        // Uppercase hex from another tool is normalized.
        assert_eq!(
            parse_checksum(&format!("{}  file\n", hex.to_uppercase())),
            Some(hex)
        );
        // Wrong length or non-hex text is rejected.
        assert_eq!(parse_checksum("abc  file\n"), None);
        assert_eq!(
            parse_checksum(&format!("{}z  file\n", "a".repeat(63))),
            None
        );
        assert_eq!(parse_checksum(""), None);
    }

    #[test]
    fn target_triple_is_one_of_the_release_targets() {
        let target = target_triple().expect("tests run on a supported platform");
        assert!([
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "x86_64-apple-darwin",
            "aarch64-apple-darwin",
        ]
        .contains(&target));
    }

    #[test]
    fn replace_binary_swaps_content_and_sets_executable_bit() {
        let dir = std::env::temp_dir().join(format!(
            "nnnyaz-update-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let current = dir.join("nnnyaz");
        let new_bin = dir.join("new-nnnyaz");
        fs::write(&current, b"old").unwrap();
        fs::write(&new_bin, b"new").unwrap();

        replace_binary(&current, &new_bin).unwrap();
        assert_eq!(fs::read(&current).unwrap(), b"new");
        assert_eq!(
            fs::metadata(&current).unwrap().permissions().mode() & 0o777,
            0o755
        );
        // No temp file is left behind.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n.to_string_lossy().contains(".update-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        fs::remove_dir_all(dir).unwrap();
    }
}
