# PROJECT_MAP.md — карта проекта Freefall (graphify)

> Автоматически построенная карта архитектуры репозитория
> **walidboulanouar/freefall** (клон: `upstream-freefall/`).
> Построена: 2026-12-18 · graphify 0.9.105 · корпус 741 файл (~1.55 млн слов).
>
> Полные данные: `graphify-out/graph.json` (15 174 узла, 39 154 рёбра,
> 501 сообщество), аудит `graphify-out/GRAPH_REPORT.md`,
> интерактивный граф `graphify-out/graph.html` (агрегированное
> сообщество-представление: 501 узел-сообщество, 2433 межсообщественных ребра).

---

## 1. Как пользоваться картой

| Задача | Инструмент |
|---|---|
| Посмотреть граф интерактивно | `graphify-out/graph.html` в браузере |
| Найти, где определён символ / кто его вызывает | `graphify query "<вопрос>"` (BFS по графу) |
| Краткий explanation узла | `graphify explain "<узел>"` |
| Путь между двумя понятиями | `graphify path "<A>" "<B>"` |
| Инкреимальное обновление после изменений | `graphify upstream-freefall --update` |
| Аудит качества экстракции | `graphify-out/GRAPH_REPORT.md` |

ID узлов детерминированы: `{путь_файла_без_расширения}_{сущность}`,
например `src_freefall_server_session_session`, `clients_core_src_lines_parse`.
Сообщества в `graph.json` несут поле `community_name` (заполнено для топ-45).

## 2. Состав корпуса

```
741 файл · ~1 555 396 слов
  code:     677  (343 .py, 193 .swift, 82 .rs, 25 .json, 16 .sh, 9 .toml, 5 .yml, …)
  document:  26  (README, MONOREPO, release notes, SEO-страницы docs/, lock-файлы)
  image:     22  (скриншоты UI, логотипы, баннеры — 8 UI-скриншотов экстрагированы,
                  14 пропущены как логотипы/дубликаты/фикстуры, см. §7)
  video:     16  (на самом деле WAV-фикстуры голосовых тестов — не транскрибировались)
```

AST-экстракция кода: **15 127 узлов, 41 650 рёбер** (детерминированно, без LLM).
Семантическая экстракция (10 субагентов, 34 файла): **393 узла, 538 рёбер,
6 гиперрёбер** (88% EXTRACTED / 12% INFERRED по всему графу).

## 3. Карта модулей upstream-freefall

```
upstream-freefall/
├── src/freefall/            Python brain (110 файлов)
│   ├── server/              WS-сервер: __init__.py (Hub, owner-handshake,
│   │                        control-канал), session.py (1683 строки — цикл
│   │                        сессии, туры, подтверждения), dispatch.py, routines.py
│   ├── cli.py (1737 строк)  freefall run|doctor|replay|bench|serve|mcp|update
│   ├── providers/           14 LLM-провайдеров (openai, anthropic, gemini,
│   │                        openrouter, deepseek, chatgpt, ollama-совместимые,
│   │                        live: gemini_live, openai_realtime; fake)
│   ├── decide/              fast-decision модели (jev, nemotron, openai, gemini)
│   ├── safety/              gate, killswitch, egress, terminal, acting
│   ├── audio/               источники (mic/WAV), VAD, STT (вкл. whisper-local),
│   │                        voice pipeline, early transcriber
│   ├── live/                live-агент (gemini, openai, qwen, interactions)
│   ├── capture/             backends, capturer, displays (вкл. _win), gate, ring
│   ├── act/                 исполнение на macOS (ax, quartz, windows, keys,
│   │                        mapping, focus, interrupt, interrupt_win)
│   └── point/               pointer lane (dexter)
├── app/                     macOS клиент (193 .swift файла)
│   ├── Sources/FreefallCore/    чистая логика: Protocol, Commands, CommandBox,
│   │                            BrainLaunch, Shortcuts, DiagnosticReport,
│   │                            Disclosure, Safety, Mapping, Keys, Draw, …
│   ├── Sources/FreefallClient/  системный слой: BrainProcess, BrainConnection,
│   │                            ClientSession, Capture, Speech, InputTap,
│   │                            UI/ (Overlay, DrawLayer, DrawShots, BuddyModel,
│   │                            Theme, Flight), Audio, AX, Executor, …
│   └── Sources/FreefallApp/     SwiftUI UI: AppState, PopoverView, OnboardingView,
│                                SettingsView, HistoryView, main (menu bar/tray),
│                                ShortcutRecorder, UpdateController, …
├── clients/                 Rust workspace (82 .rs файла)
│   ├── protocol/            wire-контракт для клиентов и Rust brain (lib.rs, brain.rs)
│   ├── core/                раннер/сессия/транспорт/строки/план/safety/privacy/
│   │                        consent/disclosure/owner/media/fakes (общие для Win+Linux)
│   ├── windows/             freefall-windows: brain.rs (запуск bundled brain),
│   │                        frame.rs (WGC capture), winlist.rs (окна/pid),
│   │                        uia.rs (UIA), keys.rs (SendInput), hooks.rs (Esc×2),
│   │                        background.rs, win/{capture,input,jpeg,monitor,probe,ax}
│   ├── linux/               freefall-linux (AT-SPI, X11/Wayland)
│   └── brain/               Rust brain (фазы): pycompat, gate (deny-правила),
│                            lines (грамматика команд)
├── protocol/                freefall-protocol.v1.json (каноническая схема, 538 строк)
├── tests/                   тесты brain + фикстуры (voice WAV, fixtures)
├── docs/                    сайт/SEO-страницы, release notes, what-leaves-your-computer
├── benchmarks/              speed harness, model picks
├── packaging/               homebrew-формулы
└── scripts/                 CI, lock-файлы brain (macOS/Windows), dmg_brain.py
```

## 4. Ключевые сообщества (топ по размеру, с метками)

| # | Узлов | Сообщество | Что внутри |
|---|---|---|---|
| 0 | 438 | Стандартная библиотека Python и тестовый стенд | stdlib-узлы, fake_brain.py |
| 1 | 401 | CLI-инфраструктура и stdlib-парсинг | ArgumentParser, is_trusted, check_mode |
| 2 | 386 | Fake-провайдер и демо-скрипты | FakeProvider, scripted demo |
| 3 | 241 | Asyncio-сервер и управление сессиями | http_server, turn limits, close pooled clients |
| 4 | 188 | Тесты и HTTP-клиент (pytest) | httpx, pytest, ConfigError |
| 5 | 171 | Swift-клиент: Connect и ClientSession | ClientSession.swift, capabilities, mayTalk |
| 6 | 161 | Headless-клиент freefall-client (Swift) | main.swift, OverlayDemo, Probe, Update |
| 7 | 144 | AppState macOS-приложения | AppState, brainProviderSpec, autoStartBrain |
| 8 | 137 | MCP-сервер и базовые модели | Hub, owner_proof, serve, mcp_server_fastmcp |
| 9 | 134 | SwiftUI-слой (формы и переходы) | KeyCheckPhase, acceptDisclosure, runDemo |
| 10 | 134 | Захват кадров (FrameSource) | PixelFormat BGRX/RGBX, frame_source |
| 11 | 134 | Ядро brain: цикл задачи и gate | Brain, dispatch, RunResult |
| 12 | 125 | Парсер командных строк (Rust) | commands.rs, alias, clean, Command |
| 13 | 122 | Accessibility-backend и действия | backend.rs, AxAction, Focus, Insert |
| 14 | 117 | Протокол Swift: типы и лейблы | Protocol.swift, AgentLabel, idle/listening |
| 15 | 111 | Подтверждения и финализация турна | answered, gate.finalize, CLI confirm |
| 16 | 108 | Захват экрана (macOS) | CapturedFrame, ScreenCapturer |
| 17 | 108 | Обновления | update.py, http_client, Feed |
| 18 | 98 | Настройки голоса и ChatGPT-план | speechModel, ChatGPTSignInControls |
| 20 | 96 | InputArbiter и CGEvent | UserInputTap, Decision, FrameHistory |
| 22 | 96 | Linux AT-SPI backend | atspi.rs, Accessible |
| 25 | 89 | Rust core: lib и запуск | bare_launch.rs, bundled_python |
| 26 | 87 | Тесты протокола | test_protocol_spec.py, envelope |
| 28 | 85 | Планы захвата и пиксели (Windows) | CapturePlan, pixels.rs, FRAME_WIDTH 1920 |
| 30 | 84 | Deny-правила safety gate (Rust) | deny.rs, ansi_c, escape-коды |
| 31 | 80 | Исполнитель команд | Executor, ExecResult, release_all |
| 34 | 78 | Аудио: источники, VAD, STT | sources.py, mic_chunks, sounddevice |
| 36 | 77 | Safety gate Rust: правила | gate/src/lib.rs, DEFENDER_REASON |
| 37 | 76 | AppDelegate macOS | commandBoxPresentation, Hotkey, StatusIcon |
| 38 | 76 | Тесты Windows-клавиш | keys.rs, wheel_deltas, cut-short batch |
| 39 | 74 | Запуск brain (BrainLaunch.swift) | bundledPython, childEnvironment, OwnerRole |
| 40 | 73 | Consent и целевые элементы | drive_consent, window rects |
| 42 | 70 | Речевой слой macOS | VoicePlayer, OpenAISpeech, system |
| 43 | 70 | Онбординг | Onboarding.swift, OnboardingFlow, Facts |

Полный список 501 сообщества — в `graphify-out/GRAPH_REPORT.md` (раздел Communities).

## 5. God Nodes (самые связанные абстракции)

1. `Config` — 366 рёбер (конфигурация brain; 287 INFERRED-рёбер — проверять вручную)
2. `AppState` — 255 (состояние macOS-приложения, мост UI↔клиент↔brain)
3. `client()` — 185, `send()` — 185 (транспорт/отправка событий)
4. `Frame` — 183 (кадр экрана через все слои)
5. `parse_line()` — 177 (парсер командных строк)
6. `as_brain_host()` — 177 (привязка target-приложения)
7. `Session` — 175 (серверная сессия brain)
8. `ClientSession` — 161 (клиентская сессия, betweenness 0.354 — главный мост)
9. `SafetyGate` — 146 (safety gate)

## 6. Гиперрёбра (групповые связи)

- **Safety Ruleset Shared Across Docs** — правила безопасности, общие для README,
  SECURITY, protocol/README, PR-шаблона, CONTRIBUTING.
- **Client-Brain Wire Protocol Contract** — протокол как контракт: schema + envelope +
  Rust workspace + тесты спеки.
- **Benchmark Measurement Flow** — бенчмарки скорости и выбор моделей.
- **Brain dependency locks** — общие пины зависимостей macOS/Windows lock-файлов.
- **Privacy data flow by model role** — что уходит brain'у по ролям моделей
  (planner/decision/STT/live/grounder) — страница what-leaves-your-computer.

## 7. Честный аудит (что пропущено и что предупреждает)

- **Пропущены 14 изображений** (осознанно, ради стоимости): логотипы
  (freefall-logo-*), hero-баннеры (readme-hero-*), спонсорские баннеры (looot-*),
  гифки hook-talk (дубликаты), favicon/og, тестовый фикстур frame.jpg,
  packaging-иконка freefall.svg. Они не stamped в манифесте и будут
  пере-очережены при следующем `--update`.
- **WAV-фикстуры** (16 файлов tests/fixtures/voice*) не транскрибировались:
  это тестовые аудиообразцы, а не контент.
- **GRAPH HEALTH WARNING**: 2631 dangling-endpoint ребро (ссылки на
  внешние/stdlib-символы вне корпуса), 119 self-loop, ~2700 схлопнутых
  рёбер (мульти-рёбра в неориентированном графе). missing_endpoint_edges = 0 —
  рёбер на несуществующие узлы экстракции нет. Для навигации граф пригоден.
- **14 файлов кода без символов** (Cargo.toml и пустые lib.rs Rust brain-фаз).
- **886 слабо связанных узлов** — много тестовых функций-листьев; это нормально
  для репозитория с плотным тестовым покрытием.
- Семантическая экстракция выполнена хост-агентом (без GEMINI_API_KEY):
  0 учтённых LLM-токенов в cost.json (счётчик не заполнялся субагентами).

## 8. Как карта использована для WINDOWS_GUI_SPEC.md

| Раздел спеки | Узлы/сообщества карты |
|---|---|
| Протокол, envelope, события | c26 (test_protocol_spec), c14 (Protocol.swift), c48/c95 (AX-типы), гиперребро Wire Protocol Contract |
| Запуск brain, порт, probe | c39 (BrainLaunch.swift), c53 (BrainProcess), c25 (Rust core lib), c138 (owner token, next free port) |
| Командные строки | c12 (commands.rs Rust), c19 (parse_line act), c24 (Commands.swift), c119 (lines.rs) |
| Confirmations | c15 (подтверждения/финализация), c59 (ConfirmPolicy), c147 (quit/close rules) |
| Захват/кадры | c10 (FrameSource), c16 (CapturedFrame), c28 (CapturePlan Windows), c54 (D3D11 monitor), c114 (MSSBackend JPEG) |
| Windows-бэкенды | c38 (keys.rs тесты), c72 (winlist hwnd), c80 (store apps/terminal), c96 (SendInput INPUT), c146 (UIA control types) |
| UI macOS | c7 (AppState), c9/c33 (SwiftUI/ViewState), c37 (AppDelegate), c43 (Onboarding), c71/c101 (Buddy), c103/c46/c83 (Draw), c110 (ShortcutRecorder), c50 (DiagnosticReport), c158 (UpdateController) |
| Аудио/голос | c34 (audio), c42 (Speech/TTS), c45 (OnDeviceSpeech), c111 (MicStreamer), c131 (VAD), c84 (EarlyTranscriber) |
