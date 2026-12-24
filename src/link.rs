// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.
//! Which paths named inside an image file may be opened.

use std::path::Path;

/// Whether `target`, the path an image names for the disk under it, may be
/// opened. Refused: devices, and a network share other than the one the image
/// itself is on. Just opening a share sends the user's credentials to the
/// server it names, so this is asked before the path is touched at all.
pub(crate) fn may_follow(image: &Path, target: &Path) -> bool {
    let target = normal(target);
    // Elsewhere than Windows, the automounter's folders are the network paths.
    if cfg!(not(windows))
        && let Some(theirs) = automounted(&target)
        && automounted(&normal(image)) != Some(theirs)
    {
        return false;
    }
    if target.starts_with(r"\??\") || target.starts_with(r"\\.\") {
        return false;
    }
    if let Some(rest) = target.strip_prefix(r"\\?\") {
        // A volume by its GUID or a drive letter: both local.
        return rest.to_ascii_lowercase().starts_with("volume{")
            || rest.as_bytes().get(1) == Some(&b':');
    }
    if !target.starts_with(r"\\") {
        return true;
    }
    let ours = normal(image);
    share(&target).is_some_and(|theirs| share(&ours) == Some(theirs))
}

/// `path` with backslashes only, `\\?\UNC\` written as `\\`.
fn normal(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', r"\");
    match text.get(..8) {
        Some(head) if head.eq_ignore_ascii_case(r"\\?\UNC\") => {
            format!(r"\\{}", text.get(8..).unwrap_or_default())
        }
        _ => text,
    }
}

/// The host of a path into an automounter's folder (`/net/<host>`,
/// `/Network/Servers/<host>`), where looking is what mounts it. `path` has
/// backslashes and is taken as written, `..` included.
fn automounted(path: &str) -> Option<&str> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.strip_prefix('\\')?.split('\\') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            name => parts.push(name),
        }
    }
    match parts.as_slice() {
        ["net", host, ..] | ["Network", "Servers", host, ..] => Some(host),
        _ => None,
    }
}

/// The server and share of a UNC path, in lower case.
fn share(path: &str) -> Option<(String, String)> {
    let mut parts = path.strip_prefix(r"\\")?.split('\\');
    let server = parts
        .next()
        .filter(|s| !s.is_empty() && *s != "?" && *s != ".")?;
    let name = parts.next().filter(|s| !s.is_empty())?;
    Some((server.to_lowercase(), name.to_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automounted_hosts_are_seen_through_dot_dot() {
        assert_eq!(automounted(r"\net\evil\base"), Some("evil"));
        assert_eq!(automounted(r"\home\u\..\..\net\evil\base"), Some("evil"));
        assert_eq!(automounted(r"\Network\Servers\evil\base"), Some("evil"));
        assert_eq!(automounted(r"\home\net\base"), None);
        let followed = may_follow(Path::new("/home/u/child"), Path::new("/net/evil/base"));
        assert_eq!(followed, cfg!(windows));
    }

    #[test]
    fn shares_and_devices_are_not_followed() {
        let local = Path::new(r"C:\images\child");
        for bad in [
            r"\\evil\share\base",
            "//evil/share/base",
            r"\\?\UNC\evil\share\base",
            r"\\.\PhysicalDrive0",
            r"\??\UNC\evil\share\base",
            r"\\?\GLOBALROOT\Device\Harddisk0",
        ] {
            assert!(!may_follow(local, Path::new(bad)), "{bad}");
        }
        for good in [r"D:\base", "base", r"\\?\Volume{0f6d}\base", r"\\?\C:\base"] {
            assert!(may_follow(local, Path::new(good)), "{good}");
        }
        let shared = Path::new(r"\\nas\vms\child");
        assert!(may_follow(shared, Path::new(r"\\NAS\vms\base")));
        assert!(!may_follow(shared, Path::new(r"\\nas\other\base")));
    }
}
