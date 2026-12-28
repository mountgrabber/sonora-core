# yandex

The Yandex Music provider for Sonora: device-code sign-in, the catalogue and library over the
Music API, playback through the shared engine, stations («Моя волна», «Любимое», the radio's
genre tiles), and the FckCensor replacements for censored and blocked tracks.

This crate is part of Sonora and is licensed under the GNU General Public License v3.0 or later,
like the rest of the workspace (`COPYING` at the repository root).

## Sources and credits

The provider is written for Sonora, in the same shape as the other provider crates (see
`crates/tidal` and `crates/deezer`). Where it follows the conventions of another project, it is
credited here:

- **FckCensor** by Hazzz895 — MIT License, <https://github.com/Hazzz895/FckCensor>. The
  replacement-list logic in `src/censor.rs` and the override rules in `src/wire.rs`
  (track/album/artist overrides, `inheritAlbumCovers`, `spoofTrack`,
  `replaceArtistsInAlbumVolumes`, auto insertions, replacement audio) follow that addon.
- **FckCensorData** by Hazzz895 — <https://github.com/Hazzz895/FckCensorData>. The list is
  downloaded at runtime from that repository; it is not redistributed in this crate.
- **PulseSync-mod** by PulseSync — MIT License,
  <https://github.com/PulseSync-LLC/PulseSync-mod>. The rotor endpoints and their request
  bodies were checked against the behaviour of the Yandex Music desktop client it documents.
- **yamusic-rs** by SpolzerMod — GPL-3.0-only, <https://github.com/SpolzerMod/yamusic-rs>.
  Its `crates/core` was used as a reference for the rotor («Моя волна») session flow and the
  wave-setting seeds.

Yandex Music is a trademark of Yandex. This crate is an unofficial client; the name and the
mark are used only to point at the service.
