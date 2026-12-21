// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Release and source Flatpaks hold no network access and no way out of the sandbox: they are updated by the software center.
fn finish_args(manifest: &str) -> Vec<&str> {
    manifest
        .split("finish-args:")
        .nth(1)
        .unwrap_or_default()
        .lines()
        .take_while(|line| line.is_empty() || line.starts_with(' ') || line.starts_with('#'))
        .filter_map(|line| line.trim().strip_prefix("- "))
        .map(|arg| arg.trim_matches(['\'', '"']))
        .collect()
}

#[test]
fn flatpak_has_no_network_or_host_access() {
    let manifests = [
        include_str!("../../../packaging/linux/flatpak/io.github.bluetwinklez.lantern-vector.bundle.yml"),
        include_str!("../../../packaging/linux/flatpak/io.github.bluetwinklez.lantern-vector.yml"),
    ];
    let args = manifests.map(finish_args);
    assert_eq!(args[0], args[1], "source and release permissions must agree");
    for permissions in args {
        for refused in ["--share=network", "--talk-name=org.freedesktop.Flatpak"] {
            assert!(!permissions.contains(&refused), "the Flatpak must not hold {refused}");
        }
    }
}
