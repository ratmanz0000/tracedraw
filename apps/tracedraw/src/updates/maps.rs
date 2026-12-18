//! Rolling Windows ZIP published by this fork. The tag and package
//! version can stay constant across several successful workflow runs.
use super::{parse_version, ApiRelease, Kind, Package, Release};

pub(super) const API: &str =
    "https://api.github.com/repos/ratmanz0000/tracedraw/releases/tags/maps-windows";
pub(super) const PAGE: &str = "https://github.com/ratmanz0000/tracedraw/releases/tag/maps-windows";
const ZIP: &str = "TraceDraw-maps-windows-x86_64.zip";
const URL: &str = "https://github.com/ratmanz0000/tracedraw/releases/download/maps-windows/TraceDraw-maps-windows-x86_64.zip";

pub(super) fn build() -> Option<&'static str> {
    option_env!("TRACEDRAW_MAPS_BUILD").filter(|s| number(s).is_some())
}

fn number(text: &str) -> Option<(u64, u64)> {
    let (run, attempt) = text.split_once('.')?;
    if !run
        .bytes()
        .chain(attempt.bytes())
        .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let pair = (run.parse().ok()?, attempt.parse().ok()?);
    (pair.0 > 0 && pair.1 > 0).then_some(pair)
}

pub(super) fn newer(version: &str, current: &str, local: Option<&str>) -> bool {
    let Some((base, build)) = version.split_once("-maps.") else {
        return false;
    };
    let (Some(v), Some(c), Some(remote)) =
        (parse_version(base), parse_version(current), number(build))
    else {
        return false;
    };
    v > c || (v == c && remote > local.and_then(number).unwrap_or_default())
}

pub(super) fn parse(
    json: &str,
    current: &str,
    local: Option<&str>,
    kind: Kind,
) -> Result<Option<Release>, String> {
    let r: ApiRelease = serde_json::from_str(json).map_err(|e| e.to_string())?;
    if r.draft || r.tag_name != "maps-windows" || r.html_url != PAGE {
        return Err("Unexpected Maps release".into());
    }
    let body = r.body.as_deref().unwrap_or_default();
    let mut versions = body
        .lines()
        .filter_map(|line| line.strip_prefix("Maps version: "));
    let Some(version) = versions.next() else {
        // The original unnumbered ZIP predates the new channel.
        return Ok(None);
    };
    let (base, build) = version.split_once("-maps.").ok_or("Invalid Maps version")?;
    if versions.next().is_some()
        || base.split('.').count() != 3
        || !base.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || parse_version(base).is_none()
        || number(build).is_none()
    {
        return Err("Invalid Maps version".into());
    }
    if !newer(version, current, local) {
        return Ok(None);
    }
    let mut files = r.assets.iter().filter(|a| a.name == ZIP);
    let file = files.next().ok_or("Missing Maps ZIP")?;
    let hash = file
        .digest
        .as_deref()
        .and_then(|s| s.strip_prefix("sha256:"))
        .ok_or("Missing Maps digest")?;
    // A rolling release briefly has new bytes and old notes during upload.
    let mut hashes = body
        .lines()
        .filter_map(|line| line.strip_prefix("ZIP SHA-256: "));
    if files.next().is_some()
        || file.browser_download_url != URL
        || file.size == 0
        || hash.len() != 64
        || !hash.bytes().all(|b| b.is_ascii_hexdigit())
        || !hashes.next().is_some_and(|s| s.eq_ignore_ascii_case(hash))
        || hashes.next().is_some()
    {
        return Err("Inconsistent Maps ZIP metadata".into());
    }
    Ok(Some(Release {
        version: version.to_owned(),
        page: PAGE.into(),
        download: Some(URL.into()),
        installer: (kind == Kind::Portable).then(|| Package {
            url: URL.into(),
            sha256: hash.to_ascii_lowercase(),
            size: file.size,
        }),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires a downloaded Maps release in TRACEDRAW_MAPS_TEST_DIR"]
    fn verify_downloaded_maps_zip() {
        let dir = std::path::PathBuf::from(std::env::var_os("TRACEDRAW_MAPS_TEST_DIR").unwrap());
        let json = std::fs::read_to_string(dir.join("live.json")).unwrap();
        let mut fixture: serde_json::Value = serde_json::from_str(&json).unwrap();
        let notes = fixture["body"].as_str().unwrap();
        if !notes.lines().any(|line| line.starts_with("Maps version: ")) {
            assert_eq!(parse(&json, "0.0.0", None, Kind::Portable), Ok(None));
            // Older archives predate numbered builds. Simulate just the
            // new line while checking the actual asset URL, size and bytes.
            fixture["body"] = format!("{notes}\nMaps version: 0.60.2-maps.72.1").into();
        }
        let r = parse(&fixture.to_string(), "0.0.0", None, Kind::Portable)
            .unwrap()
            .unwrap();
        let pkg = r.installer.unwrap();
        let path = dir.join(ZIP);
        let mut input = std::fs::File::open(path).unwrap();
        let verified = dir.join(format!("verified-{}.zip", std::process::id()));
        super::super::save_verified(&mut input, &pkg, &verified, &mut |_| Ok(())).unwrap();
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&verified).unwrap()).unwrap();
        assert_eq!(zip.len(), 1);
        let mut entry = zip.by_index(0).unwrap();
        assert_eq!(entry.name().unwrap(), "tracedraw.exe");
        assert_eq!(
            std::io::copy(&mut entry, &mut std::io::sink()).unwrap(),
            entry.size()
        );
        drop(entry);
        drop(zip);
        std::fs::remove_file(verified).unwrap();
    }
    fn fixture() -> serde_json::Value {
        let hash = "ab".repeat(32);
        serde_json::json!({"tag_name":"maps-windows","draft":false,"prerelease":true,"html_url":PAGE,
            "body":format!("Maps version: 0.60.2-maps.72.2\r\n\r\nZIP SHA-256: {}",hash.to_uppercase()),
            "assets":[{"name":ZIP,"size":123,"browser_download_url":URL,"digest":format!("sha256:{hash}")}]})
    }
    #[test]
    fn rolling_versions_and_package_type() {
        let json = fixture().to_string();
        let r = parse(&json, "0.60.2", Some("72.1"), Kind::Portable)
            .unwrap()
            .unwrap();
        assert_eq!(r.version, "0.60.2-maps.72.2");
        assert_eq!(r.installer.unwrap().url, URL);
        for current in ["72.2", "73.1"] {
            assert_eq!(
                parse(&json, "0.60.2", Some(current), Kind::Portable),
                Ok(None)
            );
        }
        assert_eq!(
            parse(&json, "0.61.0", Some("1.1"), Kind::Portable),
            Ok(None)
        );
        assert!(parse(&json, "0.60.2", None, Kind::Setup)
            .unwrap()
            .unwrap()
            .installer
            .is_none());
        let mut old = fixture();
        old["body"] = "Source commit abc".into();
        assert_eq!(
            parse(&old.to_string(), "0.60.2", Some("72.2"), Kind::Portable),
            Ok(None)
        );
    }
    #[test]
    fn reject_incomplete_or_wrong_channel() {
        for path in [
            "/draft",
            "/tag_name",
            "/html_url",
            "/assets/0/name",
            "/assets/0/browser_download_url",
            "/assets/0/size",
            "/assets/0/digest",
            "/body",
        ] {
            let mut v = fixture();
            let bad = match path {
                "/draft" => true.into(),
                "/assets/0/size" => 0.into(),
                "/body" => "Maps version: 0.60.2-maps.72.2\nZIP SHA-256: bad".into(),
                _ => "wrong".into(),
            };
            *v.pointer_mut(path).unwrap() = bad;
            assert!(
                parse(&v.to_string(), "0.60.2", Some("71.1"), Kind::Portable).is_err(),
                "{path}"
            );
        }
    }
}
