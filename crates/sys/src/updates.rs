//! Whether GitHub has a release newer than this build.

use serde::Deserialize;

const HOST: &str = "api.github.com";
/// Pre-releases, the nightly among them, are never the latest release.
const PATH: &str = "/repos/janeblower/easyrazer/releases/latest";
const LIMIT: usize = 512 * 1024;
/// Where the release assets live; the service never takes a host or a path from a client.
pub const ASSET_HOST: &str = "github.com";
const ASSET_DIR: &str = "/janeblower/easyrazer/releases/download";
/// The sums of a release's installers, one `hash  name` line each.
pub const SUMS: &str = "SHA256SUMS";

#[derive(Deserialize)]
struct Latest {
    tag_name: String,
}

/// The numbers of `1.2.3`; `None` for anything else, such as a branch name.
fn numbers(version: &str) -> Option<Vec<u64>> {
    version.trim().trim_start_matches('v').split('.').map(|p| p.parse().ok()).collect()
}

/// A release build: `0.0.0` marks a local or nightly build, which has no place among releases.
pub fn is_release(version: &str) -> bool {
    numbers(version).is_some_and(|n| n.iter().any(|&x| x > 0))
}

/// `candidate` is a later version than `current`; `1.2` and `1.2.0` are the same.
pub fn newer(candidate: &str, current: &str) -> bool {
    let (Some(mut a), Some(mut b)) = (numbers(candidate), numbers(current)) else { return false };
    let len = a.len().max(b.len());
    a.resize(len, 0);
    b.resize(len, 0);
    a > b
}

/// The tag of the latest release.
pub fn latest() -> Result<String, String> {
    let body = crate::download(HOST, PATH, LIMIT).map_err(|e| e.to_string())?;
    let latest: Latest = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    if numbers(&latest.tag_name).is_none() {
        return Err(format!("unexpected release tag {}", latest.tag_name));
    }
    Ok(latest.tag_name)
}

/// The installer for this build's architecture.
pub fn installer_name() -> &'static str {
    if cfg!(target_arch = "aarch64") { "EasyRazer-setup-arm64.exe" } else { "EasyRazer-setup-x64.exe" }
}

/// Why `tag` is no update for `current`, if it is none: a local or nightly build is never
/// updated, and nothing older or equal is installed over a newer one.
pub fn check_update(tag: &str, current: &str) -> Result<(), String> {
    if numbers(tag).is_none() {
        return Err(format!("unexpected release tag {tag}"));
    }
    if !is_release(current) {
        return Err("this is a development build".into());
    }
    if !newer(tag, current) {
        return Err(format!("{tag} is not newer than {current}"));
    }
    Ok(())
}

/// The path of the asset `name` of release `tag` on `ASSET_HOST`; the tag is a version
/// number, so it cannot lead the path elsewhere.
pub fn asset_path(tag: &str, name: &str) -> Result<String, String> {
    if numbers(tag).is_none() {
        return Err(format!("unexpected release tag {tag}"));
    }
    Ok(format!("{ASSET_DIR}/{tag}/{name}"))
}

/// The SHA-256 `sums` (the text of `sha256sum` output) lists for `name`.
pub fn listed_sum(sums: &str, name: &str) -> Option<[u8; 32]> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.split_once(char::is_whitespace)?;
        if file.trim_start().trim_start_matches('*') != name || hash.len() != 64 {
            return None;
        }
        let mut sum = [0u8; 32];
        for (byte, pair) in sum.iter_mut().zip(hash.as_bytes().chunks(2)) {
            *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
        }
        Some(sum)
    })
}

/// `data` is the file `sums` lists as `name`.
pub fn verify(data: &[u8], sums: &str, name: &str) -> Result<(), String> {
    let listed = listed_sum(sums, name).ok_or_else(|| format!("{SUMS} does not list {name}"))?;
    let actual = crate::sha256(data).map_err(|e| e.to_string())?;
    if actual != listed {
        return Err(format!("{name} does not match its checksum in {SUMS}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn the_sum_is_found_by_file_name() {
        let sums = format!("{}  EasyRazer-setup-arm64.exe
{ABC} *EasyRazer-setup-x64.exe
", "00".repeat(32));
        assert_eq!(listed_sum(&sums, "EasyRazer-setup-x64.exe").map(|s| s[0]), Some(0xba));
        assert_eq!(listed_sum(&sums, "EasyRazer-setup-arm64.exe"), Some([0; 32]));
        assert_eq!(listed_sum(&sums, "setup.exe"), None);
        assert_eq!(listed_sum("zz  EasyRazer-setup-x64.exe", "EasyRazer-setup-x64.exe"), None);
        assert_eq!(listed_sum(&format!("{}  EasyRazer-setup-x64.exe", &ABC[..62]), "EasyRazer-setup-x64.exe"), None);
    }

    #[test]
    fn only_a_matching_sum_passes() {
        let sums = format!("{ABC}  EasyRazer-setup-x64.exe
");
        assert_eq!(verify(b"abc", &sums, "EasyRazer-setup-x64.exe"), Ok(()));
        assert!(verify(b"abd", &sums, "EasyRazer-setup-x64.exe").is_err());
        assert!(verify(b"abc", &sums, "EasyRazer-setup-arm64.exe").is_err());
        assert!(verify(b"abc", "", "EasyRazer-setup-x64.exe").is_err());
    }

    #[test]
    fn only_a_later_release_over_a_release_build_updates() {
        assert!(check_update("0.11.0", "0.10.0").is_ok());
        assert!(check_update("0.10.0", "0.10.0").is_err());
        assert!(check_update("0.9.0", "0.10.0").is_err());
        assert!(check_update("0.11.0", "0.0.0").is_err());
        assert!(check_update("nightly", "0.10.0").is_err());
    }

    #[test]
    fn the_asset_is_in_our_repository_and_for_our_architecture() {
        assert_eq!(
            asset_path("0.11.0", "SHA256SUMS").unwrap(),
            "/janeblower/easyrazer/releases/download/0.11.0/SHA256SUMS"
        );
        assert!(asset_path("0.11.0/../../x", "a").is_err());
        assert!(asset_path("../evil", "a").is_err());
        assert!(installer_name().starts_with("EasyRazer-setup-"));
    }

    #[test]
    fn versions_compare_by_number_not_by_text() {
        assert!(newer("0.10.0", "0.9.1"));
        assert!(newer("1.0", "0.99.99"));
        assert!(!newer("0.9.1", "0.9.1"));
        assert!(!newer("0.9", "0.9.0"));
        assert!(!newer("0.9.0", "0.10.0"));
        assert!(!newer("nightly", "0.9.0"));
    }

    #[test]
    fn local_and_nightly_builds_are_not_releases() {
        assert!(!is_release("0.0.0"));
        assert!(!is_release("dev"));
        assert!(is_release("0.10.0"));
    }
}
