# freefall-win-gui

> **Основано на оригинальном репозитории [Freefall](https://github.com/walidboulanouar/freefall)
> (walidboulanouar/freefall, MIT).** Этот проект портирует macOS GUI Freefall
> (плавающий Command Box, overlay-отрисовку кликов и рамок, онбординг, системный трей)
> на Windows с использованием **Rust и Tauri v2**.
>
> Based on the original [Freefall](https://github.com/walidboulanouar/freefall) repository.
> This project ports the Freefall macOS GUI (floating Command Box, click/frame overlay,
> onboarding, system tray) to Windows using **Rust and Tauri v2**.

---

## Русский

### Что это

Нативный Windows GUI-клиент для **Freefall** — голосового/текстового ИИ-агента,
управляющего компьютером. Клиент подключается к оригинальному **freefall-brain**
(Python) по локальному WebSocket `ws://127.0.0.1:8765/v1/session` и реализует
протокол `freefall-protocol.v1` поверх Tauri v2.

### Архитектура

```
┌────────────────────────── freefall-win-gui ──────────────────────────┐
│  Frontend (чистый HTML/CSS/JS)                                       │
│  ├── Command Box (главное окно: ask-поле, режимы, PTT, таймлайн)     │
│  ├── Overlay (transparent always-on-top: клики, рамки, подтверждения)│
│  └── Tray / Settings / History / Onboarding                          │
│            │  Tauri commands / events                                │
│  Rust backend (src-tauri/)                                           │
│  ├── brain.rs    — запуск/контроль freefall-brain (порт, probe,      │
│  │                 owner-token, health-check, логи)                  │
│  ├── session.rs  — WebSocket-сессия (session.create → события)       │
│  ├── protocol.rs — конверты, события, медиа-заголовки (serde)        │
│  ├── config.rs   — TOML-настройки (провайдер, режим, шорткаты)       │
│  └── winapi.rs   — DPI-awareness, метрики мониторов (windows crate)  │
└───────────────────────────────┬───────────────────────────────────────┘
                                │ WebSocket + binary media (JPEG/PCM)
                  ┌─────────────▼─────────────┐
                  │  freefall-brain (Python)   │  — оригинальный brain из
                  │  plan / safety / STT / TTS │    upstream-freefall
                  └────────────────────────────┘
```

- **Brain не портируется** — используется оригинальный Python `freefall-brain`
  (в MSI-сборке upstream едет встроенным: `brain\python\python.exe`).
- Windows-backend-функции (захват окон через `Windows.Graphics.Capture`, привязка
  `--private` по pid+start time, ввод через UIA/SendInput, hooks Esc×2) уже реализованы
  в Rust CLI `freefall-windows` из того же монорепо и будут переиспользованы/портированы.

### Статус разработки

**MVP / WIP.** Каркас инициализирован: структура Tauri v2 + Rust, типы протокола,
супервайзер brain'а, CI. Реализация по спринтам — в
[`docs/WINDOWS_GUI_SPEC.md`](docs/WINDOWS_GUI_SPEC.md) (раздел 7.5).

### Документация

| Документ | Содержание |
|---|---|
| [`docs/WINDOWS_GUI_SPEC.md`](docs/WINDOWS_GUI_SPEC.md) | Исчерпывающая техническая спецификация: протокол клиент↔brain (запуск, порт, health-check, envelope, 34 события, медиа-кадры, режимы, грамматика команд, confirmations, PTT/Live/AX/Draw), UI-сценарии macOS, gap-анализ, спецификация каркаса, дорожная карта |
| [`docs/PROJECT_MAP.md`](docs/PROJECT_MAP.md) | Карта проекта (graphify): модули, сообщества, ключевые узлы графа архитектуры upstream-freefall |

### Сборка

```powershell
# требуется Rust (stable) и WebView2 Runtime ( Win10/11 уже установлен)
cd src-tauri
cargo check
cargo test
```

Полный GUI-запуск (нужен `@tauri-apps/cli`): `npm install && npm run tauri dev`.

### Лицензия

MIT — см. [LICENSE](LICENSE). Проект основан на
[walidboulanouar/freefall](https://github.com/walidboulanouar/freefall) (MIT,
Copyright (c) 2026 Freefall contributors); оригинальный текст лицензии приведён
в том же файле.

---

## English

### What is this

A native Windows GUI client for **Freefall** — a voice/text AI agent that drives the
computer. The client talks to the original **freefall-brain** (Python) over the local
WebSocket `ws://127.0.0.1:8765/v1/session`, implementing the `freefall-protocol.v1`
contract on top of Tauri v2.

### Architecture

- **Frontend**: plain HTML/CSS/JS — floating Command Box window, transparent
  click-through overlay (clicks, frames, confirmations), tray, settings, history,
  onboarding.
- **Rust backend** (`src-tauri/`): brain process supervisor (port selection, probe,
  owner-token handshake, health-check, logs), WebSocket session client, protocol types
  (serde), TOML config, Win32 DPI/monitor helpers via the `windows` crate.
- **The brain is not ported** — the original Python `freefall-brain` from upstream is
  used (it ships embedded in the upstream MSI: `brain\python\python.exe`).
- Windows backend features (window capture via `Windows.Graphics.Capture`, `--private`
  pid+start-time binding, input via UIA/SendInput, Esc×2 hooks) already exist in the
  upstream Rust CLI `freefall-windows` and will be reused/ported.

### Status

**MVP / WIP.** The skeleton is initialized: Tauri v2 + Rust structure, protocol types,
brain supervisor, CI. Sprint-by-sprint roadmap — in
[`docs/WINDOWS_GUI_SPEC.md`](docs/WINDOWS_GUI_SPEC.md) (section 7.5).

### Documentation

| Document | Contents |
|---|---|
| [`docs/WINDOWS_GUI_SPEC.md`](docs/WINDOWS_GUI_SPEC.md) | Exhaustive technical spec: client↔brain protocol (launch, port, health-check, envelope, 34 events, media frames, modes, command grammar, confirmations, PTT/Live/AX/Draw), macOS UI scenarios, gap analysis, skeleton spec, roadmap |
| [`docs/PROJECT_MAP.md`](docs/PROJECT_MAP.md) | Project map (graphify): modules, communities, key nodes of the upstream-freefall architecture graph |

### Build

```powershell
# requires Rust (stable) and WebView2 Runtime (preinstalled on Win10/11)
cd src-tauri
cargo check
cargo test
```

Full GUI run (needs `@tauri-apps/cli`): `npm install && npm run tauri dev`.

### License

MIT — see [LICENSE](LICENSE). Based on
[walidboulanouar/freefall](https://github.com/walidboulanouar/freefall) (MIT,
Copyright (c) 2026 Freefall contributors); the original license text is included in
the same file.
