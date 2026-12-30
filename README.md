# yt-auto-cc

A standalone Rust CLI and daemon that connects to YouTube TV clients via the unofficial YouTube Lounge API (the same protocol used by [iSponsorBlockTV](https://github.com/dmunozv04/iSponsorBlockTV) and `pyytlounge`) and automatically enables closed captions (`languageCode = "en"` by default).

## Build

```bash
cargo build --release
```

The compiled binary will be at `target/release/yt-auto-cc`.

## Pairing a TV

1. On your YouTube TV app, open **Settings → Link with TV code**.
2. Run:

```bash
yt-auto-cc pair 123-456-789-012 --name "Living Room TV"
```

Spaces and dashes in the pairing code are stripped automatically. The resolved `screen_id` is saved to `~/.config/yt-auto-cc/config.toml` (override with `--config <path>`).

## Configuration

Default location: `~/.config/yt-auto-cc/config.toml`

```toml
language = "en"
re_enable_on_drop = false
remote_name = "yt-auto-cc"

[[devices]]
name = "Living Room TV"
screen_id = "YOUR_SCREEN_ID"

[[devices]]
name = "Bedroom TV"
screen_id = "ANOTHER_SCREEN_ID"
language = "en-US"          # Optional per-device override
re_enable_on_drop = true    # Optional per-device override
```

### `re_enable_on_drop`

- **`false` (default)**: `yt-auto-cc` enables captions once per video (when playback starts or resumes after an ad). If you manually turn captions off mid-video, it leaves them off.
- **`true`**: If `onSubtitlesTrackChanged` reports that captions turned off or switched away from the target language while on the same video, `yt-auto-cc` re-sends `setSubtitlesTrack`. A short cooldown (2s) and per-video retry cap (2 retries) prevent looping on videos that do not have captions in the target language.

## Running

```bash
yt-auto-cc run
# or with a custom config path:
yt-auto-cc run --config /path/to/config.toml
# verbose logging:
RUST_LOG=yt_auto_cc=debug yt-auto-cc run
```

Press `Ctrl+C` for graceful shutdown. Each configured device runs in its own supervised async task with exponential backoff (2s up to 60s) on disconnects or errors, and automatic lounge token refresh on `401`/`403` responses.

## One-Shot Debug Command

```bash
yt-auto-cc set-cc --screen-id YOUR_SCREEN_ID --video-id dQw4w9WgXcQ --language en
```

## Running Alongside iSponsorBlockTV

The YouTube Lounge API supports multiple simultaneous remote control clients connected to the same screen. `yt-auto-cc` uses its own random remote client ID and name (`yt-auto-cc`), so it can run side-by-side with iSponsorBlockTV without interfering with its session. If iSponsorBlockTV segment skips ever reset captions on your TV client, set `re_enable_on_drop = true` globally or on that specific device.
