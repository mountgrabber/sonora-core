# Yandex Music fork

This branch, `feat/yandex`, is the fork at
[mountgrabber/sonora-core](https://github.com/mountgrabber/sonora-core). It adds `crates/yandex`,
the Yandex Music provider: the Music API client and wire models, device-code auth, FckCensor
metadata overrides (`censor.rs`), playback fetch through `engine`/`sound`, links, stations and radio
(`Stations`, including `user:onyourwave` and the `settingDiversity:favorite` "Любимое" wave), and
the `MusicApi`/`Features` implementations. `crates/yandex/README.md` has the details, the credits
(yamusic-rs, FckCensor, PulseSync-mod) and the licence notes. The crate is registered in the
workspace, `crates/mobile` and the desktop app's provider list.

## Build and checks

```sh
cargo test -p yandex
cargo clippy -p yandex --all-targets
cargo fmt --check
cargo test --workspace      # when touching shared crates
```

The desktop fork at [mountgrabber/sonora](https://github.com/mountgrabber/sonora) (same branch)
consumes this branch via `scripts/with-core.sh` (`SONORA_CORE=../sonora-core`) or the flake's
`nix/merge-core.py`; see its `FORK.md`.

## Notes

- FckCensor's `list_v2.json` is downloaded at runtime into the app's cache
  (`credentials::root()/yandex/fckcensor.json`) and is not bundled in the repository.
- Keep the fork close to upstream: `upstream` is `sonorahq/sonora-core`, `main` mirrors upstream,
  and `feat/yandex` is rebased onto `upstream/main` when needed.
- Sound output on macOS: `crates/sound/src/output/mod.rs::wants_spatial` disables the AVFoundation
  spatial renderer for AirPlay devices (`output_hog::is_airplay`), since that renderer never takes
  audio for an AirPlay route; `main` has no such exclusion.
