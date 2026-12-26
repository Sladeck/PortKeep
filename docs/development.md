# Development

You need Rust 1.100 or later. On Linux, the app also needs these packages (names for Ubuntu):

```bash
sudo apt-get install -y libwebkit2gtk-4.1-dev build-essential curl wget file libxdo-dev \
  libssl-dev libayatana-appindicator3-dev librsvg2-dev xdg-utils
```

## Run from source

```bash
cargo run -p portkeep-desktop -- --config examples/demo.toml   # demo stack
cargo run -p portkeep-desktop                                  # your config
cargo run -- check                                             # validate config, print start order
```

The demo's Docker service needs the container once:
`docker create --name portkeep-demo-cache -p 18080:80 nginx:stable-alpine`.

## Build the app

```bash
cargo install tauri-cli --version "^2" --locked                # once
cd desktop && cargo tauri build                                # PortKeep.app and a .dmg in the repo's target/release/bundle/
```

The DMG step lays out its Finder window through AppleScript, so macOS asks once
to let your terminal control Finder. With `CI=true` it skips the layout instead.

The app is its own crate in a Cargo workspace (`desktop/`), not a feature of
`portkeep`: Tauri needs its own `build.rs`, `tauri.conf.json` and icons, and
`cargo build` and `cargo test` at the root never build Tauri. Test the app with
`cargo test -p portkeep-desktop`.

The window's fonts, Familjen Grotesk and JetBrains Mono, are in `ui/fonts/` with their
licence, the SIL Open Font License; the app carries both files.

## Releases

A tag builds the app for macOS (one for Apple silicon, one for Intel), Windows and Linux into a draft
release (`.github/workflows/release.yml`). Publishing the draft is what offers it to
installed apps. They update from the files named `PortKeep-update` and `.app.tar.gz`, so that the
website can count the downloads of the others.

To try the builds without a tag or a signing key, run the workflow by hand: Actions,
Release, Run workflow. The apps are on the run's page; nothing is released.

Once, before the first release, make the key pair that signs updates:

```bash
npx @tauri-apps/cli@2.13.1 signer generate -w ~/.tauri/portkeep.key
```

- Put the content of `portkeep.key.pub` in `desktop/tauri.release.conf.json`, as
  `plugins.updater.pubkey`, and commit it.
- Add the content of `portkeep.key` and its password to the repository's Actions secrets, as
  `TAURI_SIGNING_PRIVATE_KEY` and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`.
- Keep a backup of both. Installed apps accept only updates signed with this key: without
  it, their users have to install the next version by hand.

Then, for each release:

1. Set the version in `desktop/Cargo.toml` and `Cargo.toml`, run `cargo check --workspace`
   to update `Cargo.lock`, and commit.
2. Tag that commit with the version, like `v0.2.0`, and push the tag to GitHub.
3. Try the apps in the draft release, then publish it. Not as a pre-release: installed apps
   only see the latest full release.

The app is not signed with an Apple Developer ID or notarized, so macOS warns at the first
opening of a downloaded copy: allow it in System Settings, Privacy & Security.
