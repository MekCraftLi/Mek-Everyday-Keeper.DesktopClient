# Mek-Everyday-Keeper DesktopClient

Native Windows activity & context collector written in Rust.

## Target Capabilities
- Event-driven window & context tracking (`SetWinEventHook` + UI Automation)
- Single 1Hz idle & meeting/media anti-false-idle detection (`GetLastInputInfo` + audio session checks)
- Native DXGI/GDI screenshot capture with dHash deduplication and WebP encoding
- Local SQLite (WAL) persistence + `sync_outbox` + watermarked `metric_samples` sync
- Local control & query CLI (`keeper`)

## Build & Run (Windows `Mek-Host`)
```powershell
git pull
cargo build --release
```
