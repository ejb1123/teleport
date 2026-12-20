//! Keep probing, capture, reopens and tests on the same DRM render node.
//! A system can expose an Intel iGPU and one or more discrete AMD GPUs.
//! Opening a VA display alone doesn't prove the device supports the codec.
use std::{fs, path::Path};

pub(super) fn device_override() -> Option<String> {
    let device = std::env::var("TELEPORT_VAAPI_DEVICE").ok();
    #[cfg(test)]
    let device = device.or_else(|| std::env::var("TELEPORT_BENCH_RENDER_NODE").ok());
    device
}

pub(super) fn valid_node(path: &str) -> bool {
    path.strip_prefix("/dev/dri/renderD").is_some_and(|minor| {
        minor.parse::<u32>().is_ok() && minor.bytes().all(|c| c.is_ascii_digit())
    })
}

fn discover(dir: &Path, device: Option<String>) -> Vec<String> {
    // A pin is exclusive. A typo or missing device must not select a different GPU.
    if let Some(node) = device {
        return vec![node];
    }
    let mut nodes = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let node = format!("/dev/dri/{}", entry.file_name().to_string_lossy());
            if valid_node(&node) {
                nodes.push(node);
            }
        }
    }
    nodes.sort_unstable_by_key(|node| node["/dev/dri/renderD".len()..].parse::<u32>().unwrap());
    nodes
}

pub(crate) fn nodes() -> Vec<String> {
    discover(Path::new("/dev/dri"), device_override())
}

pub(crate) fn candidates(base: &str) -> Vec<String> {
    let nodes = nodes();
    if nodes.is_empty() {
        // Keep FFmpeg's default VA display available on non-DRM systems.
        return vec![base.to_owned()];
    }
    nodes
        .into_iter()
        .map(|node| format!("{base}@{node}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerates_non_contiguous_render_nodes_and_respects_an_exclusive_pin() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "card0",
            "renderD131",
            "renderD129",
            "renderD129.tmp",
            "renderD170",
            "renderD",
        ] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        assert_eq!(
            discover(dir.path(), None),
            [
                "/dev/dri/renderD129",
                "/dev/dri/renderD131",
                "/dev/dri/renderD170"
            ]
        );
        assert_eq!(
            discover(dir.path(), Some("/dev/dri/renderD131".into())),
            ["/dev/dri/renderD131"]
        );
        assert_eq!(
            discover(dir.path(), Some("/dev/dri/renderD199".into())),
            ["/dev/dri/renderD199"]
        );
        for invalid in [
            "/dev/dri/card1",
            "/dev/dri/renderD../foo",
            "renderD128",
            "/dev/dri/renderD+1",
        ] {
            assert!(!valid_node(invalid));
        }
    }
}
