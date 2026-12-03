# Cassette 0.1.0-beta.14 Windows and Linux release checklist

- Verify both tags point to the same commit and match the npm, Rust, and Tauri versions.
- Verify the rescan, media Stop, lyrics, live album sorting, keyboard, and CD metadata regressions. Wait for both signed builds, package audits, and updater signature checks. The Windows build also runs an installer smoke test.
- Check that the Windows draft contains the installer, signature, and update manifest. Check that the Linux draft contains the AppImage, its signature, the DEB, and the RPM.
- Fast-forward `main` to the tested commit and publish both drafts with the [release notes](RELEASE-NOTES-0.1.0-beta.14.md).
- Verify the public downloads, Windows update manifest, and [Linux beta feed](https://atilla-m.github.io/cassette/updates/beta/latest.json).
