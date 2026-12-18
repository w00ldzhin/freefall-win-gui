# WINDOWS_GUI_SPEC.md — спецификация портирования macOS GUI Freefall на Windows (Rust + Tauri v2)

> Статус: WIP-спецификация для планирования спринтов.
> Основано на: исходниках `walidboulanouar/freefall` (клон `upstream-freefall/`),
> графе архитектуры `graphify-out/graph.json` (15 127 узлов, 41 650 рёбер) и
> интерактивной карте `PROJECT_MAP.md`.
> Все утверждения о протоколе сверены с `protocol/freefall-protocol.v1.json`
> (канонический wire-контракт, JSON Schema draft 2020-12) и реализациями:
> Python brain (`src/freefall/`), Swift-клиент (`app/Sources/`), Rust-клиенты (`clients/`).

---

## 1. Контекст и цель

**Freefall** — голосовой/текстовый ИИ-агент управления компьютером. Архитектура:

- **freefall-brain** (Python, `src/freefall/`) — «мозг»: планирует задачи через LLM-провайдеры,
  слушает один WebSocket на `ws://127.0.0.1:8765/v1/session`, раздаёт клиенту командные строки,
  собирает результаты, выполняет safety-gate и confirmations.
- **Клиенты** — по одному на ОС: macOS (Swift, `app/`), Windows (Rust CLI, `clients/windows/`),
  Linux (Rust CLI, `clients/linux/`). Клиент захватывает экран, читает accessibility-дерево,
  отправляет скриншоты/аудио в brain и исполняет команды (клики, клавиши, ввод текста).
- **Протокол** (`protocol/freefall-protocol.v1.json`) — единый wire-контракт, проверяемый
  тестами на всех четырёх реализациях.

**Цель проекта `freefall-win-gui`:** нативный Windows GUI-клиент (Rust + Tauri v2),
портирующий UI-сценарии macOS-приложения (плавающий Command Box, overlay-отрисовка кликов/рамок,
индикатор микрофона, онбординг, настройки, история, трей) поверх уже готовой Windows-backend-части
(`clients/windows/`: захват окон, `--private`, ввод текста через UIA/SendInput, хуки Esc).

Ключевое решение: **brain не портируется** — используется оригинальный Python `freefall-brain`
(в MSI-сборке upstream он едет встроенным: `brain\python\python.exe` + hash-locked зависимости).
GUI-клиент — второй Windows-клиент на том же протоколе, рядом с CLI `freefall-windows`.

---

## 2. Архитектура Freefall (обзор по карте проекта)

Полная карта — в `PROJECT_MAP.md` и `graphify-out/` (интерактивный `graph.html`,
аудит `GRAPH_REPORT.md`, данные `graph.json`). Узлы цитируются по id-паттерну
`{путь_с_расширением_без_расширения}_{сущность}`, например `src_freefall_server_session_session`.

```
┌────────────────────────── машина пользователя ──────────────────────────┐
│                                                                          │
│  GUI-клиент (наш, Tauri v2)          freefall-brain (Python, child proc) │
│  ┌──────────────────────┐            ┌──────────────────────────────┐    │
│  │ Command Box (окно)   │  WebSocket │ Hub → Session → dispatch     │    │
│  │ Overlay (клики/рамки)│◄──/v1/───►│ providers/ (LLM-провайдеры)   │    │
│  │ Tray, Settings,      │  session   │ decide/ (fast decision)      │    │
│  │ History, Onboarding  │            │ safety/ (gate, killswitch)   │    │
│  │ Capture (WGC)        │            │ audio/ (STT, VAD)            │    │
│  │ UIA / SendInput      │            │ act/ (исполнение на Mac)     │    │
│  │ Hooks (Esc, takeover)│            │ server/ (WS + control)       │    │
│  └──────────────────────┘            └──────────────────────────────┘    │
│         ▲                                    ▲                           │
│         │ скриншоты/аудио → brain             │ ключи провайдеров (env)  │
│         │ команды/confirmations ← brain       │                          │
└──────────────────────────────────────────────────────────────────────────┘
```

Потоки данных (диаграмма `assets/freefall-feature-how-it-works.png`, узлы графа
`assets_freefall_feature_how_it_works_*`):

1. **Screen stream** — изменённые кадры (JPEG, даунскейл до 1920 по длинной стороне,
   с таймстампом и `seq`) клиент → brain.
2. **Voice** — частичные транскрипты при разговоре (push-to-talk: PCM16 24 kHz).
3. **Planner model** — любая LLM; пишет команды по одной строке на действие.
4. **Fast decision model** — «For me? Done? Risky? Stale?» (736 мс vs 2619 мс до первого текста).
5. **Safety gate** — правила + риск + «ваше да» (pill «Press Send in 3 s»).
6. **Executor** — мышь/клавиатура (на macOS; на Windows — UIA/SendInput).
7. **You stay in charge** — Esc×2 стоп, касание/ввод пользователя = пауза.
8. **Feedback loop** — свежие кадры обратно в screen stream.

---

## 3. Протокол клиент ↔ freefall-brain

### 3.1 Транспорт и endpoint

- Один WebSocket на сессию: `ws://127.0.0.1:8765/v1/session` (`x-endpoint`).
- Только loopback, если пользователь явно не включил удалённый brain (`wss://`).
- Сервер: `websockets.asyncio.server.serve`, `max_size=8 MiB`; клиент (Swift) ставит
  `maximumMessageSize = 16 MiB`.
- **Текстовый кадр = один JSON-конверт** `{type, id?, session?, ts?, data}`,
  валидируемый схемой (`additionalProperties: false` — незнакомые поля падают).
- **Бинарный кадр = медиа** с 13-байтовым заголовком (см. 3.6).
- Brain всегда заполняет `id`, `session`, `ts` (BrainEnvelope); клиентские конверты —
  без них (кроме `ts` по желанию).
- Невалидный `session.create` / истёкший таймаут → close `1008 "invalid session.create or missing consent"`.
- Любой путь кроме `/v1/session` → close `1008 "expected /v1/session"` (на этом построён probe, 3.2).

### 3.2 Жизненный цикл: запуск brain, выбор порта, health-check, probe

Референс-реализации: `app/Sources/FreefallClient/BrainProcess.swift` (macOS),
`clients/windows/src/brain.rs` (Windows CLI), `src/freefall/cli.py::cmd_serve` + `src/freefall/server/__init__.py` (brain).

**Запуск (клиентская сторона):**

1. Клиент знает `brainURL` (по умолчанию `ws://127.0.0.1:8765/v1/session`, настраивается).
2. **TCP-проверка**: принимает ли что-то соединения на host:port (`BrainProcess.listening` —
   сырой `connect()`; в Rust-клиенте — `TcpStream::connectTimeout`, `clients/windows/src/brain.rs`).
3. Если порт занят **чужой программой** — probe: WebSocket-upgrade на `ws://host:port/v1/freefall-probe`.
   Freefall-brain на любом пути делает upgrade и закрывает не-`/v1/session` путь кодом
   `1008` с reason `"expected /v1/session"`. Если закрыли именно так → это Freefall-brain,
   используем как есть (`.alreadyRunning`), **не даём ему свои ключи**. Иначе (Docker Desktop и т.п.) —
   ищем следующий свободный порт: до **10 попыток** (`fallbackPorts = 10`, т.е. 8766…8775 для 8765)
   и запускаем свой brain на первом свободном.
4. **Свой brain** запускается как child-процесс:
   - macOS: `BrainLaunch.command` — install-spec из `~/Library/Application Support/Freefall/brain.json`,
     иначе bundled-копия, иначе `uv` из кандидатов (`~/.local/bin/uv`, `/opt/homebrew/bin/uv`, …).
   - Windows (CLI): `brain\python\python.exe` рядом с `bin\` установщика; команда
     `python -I -B -m freefall.cli serve --host 127.0.0.1 --port P --only-named-hosted`.
   - Env ребёнка: ключи провайдеров (только для своего brain!), `FREEFALL_OWNER_TOKEN=<32+ байт>`
     (см. 3.3), `FREEFALL_EXIT_WITH_APP=1` (brain выходит при закрытии stdin — не переживёт клиент).
   - Логи: macOS `~/Library/Logs/Freefall/brain.log` (ротация brain.1–3.log, права 0600);
     Windows CLI хранит последние 200 строк вывода для ошибок.
5. **Health-check запуска**: опрос TCP-соединения каждые 0.2 с до `startTimeout`
   (macOS: 25 с; Windows CLI: `START_WAIT = 60 с`). Если child умер раньше — ошибка с
   «хвостом» лога (macOS: последние 4000 байт, с redact секретов; `BrainLaunch.explain`).
6. Остановка: SIGTERM → 3 с → SIGKILL; stdin закрывается всегда.

**Запуск (сторона brain):** `freefall serve --host 127.0.0.1 --port 8765` печатает
`brain listening on ws://host:port/v1/session (provider=… decider=…)`; `EADDRINUSE` →
понятная ошибка + подсказка `netstat -ano | findstr :PORT` (Windows) / `lsof -i :PORT`, exit 2.
Флаги serve: `--decider`, `--stt`, `--stt-language`, `--runs-dir` (JSONL-лог таймингов сессий),
`--pointer` (dexter), `--only-named-hosted`.

**Control-канал** (для MCP/внешних инструментов, не для GUI): POSIX — unix-сокет
`~/.freefall/control-<port>.sock` (каталог 0700); **Windows** — loopback-TCP на случайном порту,
порт + случайный токен в `~/.freefall/control-<port>.json` (защита ACL профиля), каждый запрос
несёт токен. One-line JSON request/response. GUI-клиенту не нужен, но brain его поднимает сам.

### 3.3 Owner-handshake (HMAC-SHA256, токен по env, proof по socket)

Цель: brain, запущенный приложением, обслуживает **только** его; чужой локальный процесс
не получает ни сессии, ни планирования на ключах пользователя.

1. Клиент генерирует свежий токен (≥32 байт) и кладёт в env ребёнка `FREEFALL_OWNER_TOKEN`.
   Brain читает его **один раз** и удаляет из окружения (`take_owner_token`, `server/__init__.py`).
2. Токен **никогда не пересекает socket**. Вместо этого в `session.create`:
   - `owner_nonce`: `[A-Za-z0-9]{32,128}`, свежий на сессию;
   - `owner_proof`: `hex HMAC-SHA256(token, "freefall owner app\n" + nonce)`.
3. Brain сверяет (constant-time), nonce одноразовый (`self._nonces`), и в `session.created`
   отвечает `owner_proof`: `hex HMAC-SHA256(token, "freefall owner brain\n" + nonce)`.
   Разные role-метки не дают переиграть proof одной стороны как другой.
4. Клиент **ничего не исполняет** (команды, таблицы элементов, confirmations), пока не получил
   верный brain-proof; иначе стоп «brain not verified» до первого кадра.
5. Brain с токеном обслуживает только owner-сессию: второй клиент получает
   `1008 "this brain serves only the app that started it"` (CLI-клиент выходит с кодом 3:
   «another Freefall is running»). Brain без токена (запущен вручную) обслуживает любого
   локального клиента, но тот помечает «brain not verified: this launch did not start the brain».

### 3.4 Сессия: session.create → session.created

Первый кадр — обязательно `session.create` (таймаут 10 с на сервере).

```json
{
  "type": "session.create",
  "data": {
    "client": "freefall-win-gui/0.1",
    "displays": [{"id": 1, "width_pt": 1920, "height_pt": 1080, "scale": 1.0, "origin": [0, 0]}],
    "modes": ["dry-run", "background"],
    "mode": "dry-run",
    "input_backend": "dry-run",
    "capabilities": ["ax.query", "ax.elements", "live", "voice.out"],
    "capture": "screen",
    "confirmations": true,
    "platform": "windows",
    "app_notes": true,
    "owner_nonce": "<32-128 alnum>",
    "owner_proof": "<hex hmac>"
  }
}
```

Поля `session.create` (schema `SessionCreate`):

| Поле | Тип | Смысл |
|---|---|---|
| `client` | str ≤128 | имя/версия клиента |
| `displays[]` | Display | `id`, `width_pt`, `height_pt`, `scale`, `origin` — виртуальные десктоп-координаты. Windows: per-monitor DPI v2 → физпиксели, `scale: 1` |
| `modes[]` | enum[] | какие режимы клиент поддерживает: `dry-run`, `background`, `drive`, `guide` |
| `mode` | enum | текущий режим (default `dry-run`) |
| `input_backend` | str ≤64 | чем клиент будет вводить (напр. `dry-run`, `sendinput`, `uia`) |
| `target_app` | str/null | имя exe для Private mode |
| `capabilities[]` | str[] | из `x-capabilities`: `ax.query`, `ax.elements`, `live`, `voice.out`, `draw`, `draw.visible`, `routines` |
| `drive_consent` | bool | дано ли согласие на Drive (реальный ввод) |
| `capture` | `screen`\|`app` | full-screen по умолчанию; `app` = Private (только окна target_app) |
| `confirmations` | bool | brain спрашивает подтверждение только перед quit/close шорткатами (deny-правила всегда) |
| `platform` | `macos`\|`windows`\|`linux` | под какую клавиатуру планировать: на Windows/Linux — ctrl-шорткаты, `cmd` = Win-клавиша. Absent → brain считает свою ОС |
| `app_notes` | bool | разрешены ли per-app заметки пользователя в промпте |
| `owner_nonce`/`owner_proof` | str | см. 3.3 |

Ответ brain'а — `session.created`:

```json
{
  "type": "session.created", "id": "e_1", "session": "s_1", "ts": 0.0,
  "data": {
    "session": "s_1", "brain": "freefall/0.3", "provider": "openai:gpt-5.2",
    "decider": "local", "stt": "openai", "voice_local": false,
    "routines": true, "owner_proof": "<hex hmac>"
  }
}
```

`stt` — spec speech-to-text; приложение обязано назвать компанию-получатель в disclosure,
если не `voice_local`. `routines: true` — brain принимает `routines.set` от этого клиента.

### 3.5 Конверт и полная таблица событий

Конверт: `{type*, id?, session?, ts?, data*}`; `type` — из списка ниже (34 значения).
Brain-кадры всегда с `id`, `session`, `ts`.

**client → brain (19):**

| type | data-schema | назначение |
|---|---|---|
| `session.create` | SessionCreate | старт сессии (см. 3.4) |
| `input.text.append` | InputTextAppend | текст задачи: `{text, routine_only?, replay?, spoken?}` |
| `input.audio.end` | Empty | конец push-to-talk: `{}` |
| `computer.command.results` | CommandResults | результаты исполнения: `{results:[{cmd_id, ok, at, error?, observed?}]}` |
| `computer.input.nack` | InputNack | ввод отпущен/остановлен: `{scope: user-input\|escape\|permission, cmd_ids[], released[]}` |
| `task.activate` / `task.dismiss` / `task.finish` | TaskAction | `{task_id}` — управление задачей из UI |
| `confirm.reply` | ConfirmReply | `{confirm_id, approved}` — ответ на подтверждение |
| `client.state` | ClientState | состояние клиента (см. 3.10) |
| `media.frame.meta` | FrameMeta | метаданные к бинарному кадру (см. 3.6) |
| `live.start` / `live.stop` | LiveStart / Empty | старт/стоп Live: `{provider?, speak?}` |
| `ax.result` | AXResult | ответ на `ax.query` (см. 3.13) |
| `ax.elements` | AXElements | таблица элементов привязанного target (см. 3.13) |
| `memory.set` | MemorySet | локальная память planning-а: `{text ≤2000}` |
| `answer.insert` | AnswerInsert | ввести ответ в сфокусированное поле: `{text 1..2000}` |
| `draw.event` | DrawEvent | `{kind: cleared\|dismissed\|moved\|paused\|resumed, ids?, by?}` — только draw-клиенты |
| `routines.set` | RoutinesSet | заменить именованные routines сессии: `{routines:[{name, plan}]}` ≤32 |

**brain → client (15):**

| type | data-schema | назначение |
|---|---|---|
| `session.created` | SessionCreated | ответ на create (+`owner_proof`) |
| `computer.label.updated` | LabelUpdated | `{label, detail?}` — статус: `Listening` (resting-лейбл между задачами), `Thinking`, `Working`, `Paused`, `Waiting for you`, `Idle`. На `Listening`/`Paused` клиент сбрасывает pending-команды |
| `computer.commands` | Commands | батч команд: `{cmds:[WireCommand], turn?, frame_seq?}` (см. 3.8) |
| `computer.safety.started` | SafetyEvent | gate начал проверять строку: `{cmd_id, risk?, outcome?, reason?, target?{x,y,display}, frame_seq?}` — overlay может «лететь» к target заранее |
| `computer.safety.finished` | SafetyEvent | `{cmd_id, outcome: allow\|confirm\|block, withdrawn?}` — второй раз с `withdrawn: true`, если строку не отправили |
| `confirm.request` | ConfirmRequest | `{confirm_id, cmd_id?, summary, countdown_s}` (см. 3.9) |
| `ink.draw` | InkDraw | упрощённая рисовалка Live: `{shape: circle\|rect\|arrow\|line\|text\|clear, params, color?, ttl_ms?}` |
| `say` | Say | `{text}` — реплика; озвучивается по arrival (Speech) |
| `task.updated` | TaskUpdated | `{task_id, state: active\|queued\|done\|stopped, title, notes?, routine?, origin: user\|model}` |
| `clock.report` | ClockReport | шесть часов команды в мс: `{cmd_id, obs, net, inf, line, disp, app, fb}` (See/Send/Think/Act/App/Check) |
| `error` | Error | `{code, message, speech_fallback?}` |
| `live.state` | LiveState | `{on, provider?, fps?, audio_rate?, error?}` |
| `live.transcript` | LiveTranscript | `{role: user\|agent, text, final?}` |
| `live.activity` | LiveActivity | `{who: user\|agent, active, interrupted?}` |
| `ax.query` | AXQuery | brain просит таблицу: `{query_id, app?}` |

### 3.6 Медиа-кадры (бинарные фреймы)

`x-media`: заголовок `>BdI` — **13 байт, big-endian**: `kind:uint8`, `ts:float64`, `seq:uint32`.
PCM16-сэмлы — little-endian. сопутствующий текстовый `media.frame.meta` несёт
`seq`, размеры, display, scale, `changed_rect`, `captured` (когда пиксели захвачены, на том же
клиентском часах, что `ts` и `at` результатов команд — brain по нему считает, какой кадр
«показывает» ввод).

| kind | имя | направление | payload |
|---|---|---|---|
| 1 | `screen_frame` | client → brain | JPEG (даунскейл: длинная сторона ≤1920 в Windows CLI) |
| 2 | `audio_in` | client → brain | PCM16 24 kHz mono (push-to-talk / live mic) |
| 3 | `voice_out` | brain → client | PCM16 24 kHz mono (озвучка live/речей) |

Пример текстового сопровождения кадра:

```json
{"type": "media.frame.meta", "data": {"seq": 17, "width": 1280, "height": 800,
  "display": 1, "scale": 2, "changed_rect": [], "captured": 12.483}}
```

### 3.7 Режимы и правила безопасности

`x-modes`: **`dry-run` (default)**, `background`, `drive`, `guide`.

- **Dry-run** — планировать все события, ничего не публиковать.
- **Background** — работать внутри target-приложения, курсор пользователя не двигается;
  команды — паттернами UIA/сообщениями в окна target. Требует Private mode (`--private APP`).
  Шорткаты с модификаторами — только Drive.
- **Drive** — реальные мышь/клавиатура (`SendInput`). На macOS требует consent UI;
  Windows CLI пока **отказывает** `--mode drive` (нет consent UI, TODO в `clients/core/src/runner.rs`).
- **Guide** — только объяснять и указывать: клиент **сам** отклоняет все input-posting строки.

Правила, которые держит каждый клиент (protocol/README.md):

1. Dry-run — режим по умолчанию.
2. Guide никогда не действует.
3. `platform` в `session.create` → brain планирует ctrl на Windows.
4. Full-screen capture — дефолт; Private binds (pid + время старта), fail-closed:
   нет окна — нет кадра; чужой кадр или переиспользованный pid — остановка захвата навсегда.
5. Accessibility читает только привязанный target; secure (password) поля и всё под ними
   никогда не читаются/не перечисляются; имя чужого приложения не уходит brain
   (`client.state.frontmost_app` — имя target или null).
6. **Esc×2 останавливает всё** (`computer.input.nack` scope `escape`); клиент с рисовалкой
   по одному Esc очищает рисунки и сообщает (`draw.event cleared`).
7. Рисунки никогда не публикуют ввод и не рисуются поверх password-поля.
8. Клиент без UI отклоняет каждый `confirm.request`.
9. Brain слушает только loopback.

### 3.8 Командные строки (полная грамматика)

Brain шлёт батч `computer.commands`; каждая строка — текст в том виде, как её написал model
(brain снимает маркеры, бэктики, скобки `click(...)`). Канонический парсер —
`clients/core/src/lines.rs` (та же грамматика в Python и Swift).

```text
move X Y                     навести курсор
click X Y [left|right|middle] [x1|x2|x3]
double X Y                   двойной клик
drag X1 Y1 X2 Y2             перетаскивание
scroll X Y DX DY             прокрутка
type "text"                  ввод текста (≤2000 символов)
press KEY[+KEY]              комбо (cmd++ → cmd + "+")
hold KEY | release KEY       удержать/отпустить (hold mouse [left|right|middle], release all)
wait MS                      пауза 0..10000 мс
press #N | click #N          нажать элемент N таблицы
type #N "text"               ввести в элемент N
focus #N                     сфокусировать элемент N
open "App or folder"         открыть приложение/папку (≤200 симв., без control-символов)
inspect / say / done / note / task / point ...   без ввода: ack как noop
copy X Y W H                 (WireCommand.image: region кадра frame_seq, base64 PNG в clipboard)
```

Парсертные детали (важно для паритета): числа — i32-диапазон, round half-to-even,
запятые как разделители (`click 10, 20`); кавычки `"`/`'` с эскейпами `\\ \" \' \n \t`,
неизвестный эскейп остаётся как есть; альтернативные глаголы: `doubleclick|double_click|dblclick`
→ `double`, `rightclick|right_click` → `click`, `mouse_move|hover` → `move`,
`key|hotkey|keypress` → `press`, `sleep` → `wait`, `finish` → `done`, `write` → `type`;
`type: "text"` (с двоеточием) тоже принимается.

`WireCommand` (элемент батча):

```json
{"cmd_id": "0001", "line": "click 640 360", "seq": 17, "frame_seq": 17,
 "mode": "dry-run", "target": {"x": 640, "y": 360, "display": 1}}
```

```json
{"cmd_id": "0003", "line": "press #2", "seq": 18, "frame_seq": 18,
 "mode": "background", "element": {"table": "t1", "n": 2}, "ax_only": false}
```

- `ax_only: true` — только AX-путь: если элемент отказал в AX-focus, отклонить строку
  ошибкой `ax_focus_failed`, а не кликать/печатать в центр.
- `image: {png, width, height}` — только для `copy X Y W H`.

Результат — `computer.command.results`:

```json
{"type": "computer.command.results", "data": {"results": [
  {"cmd_id": "0001", "ok": true, "at": 1.25,
   "observed": {"via": "dry-run", "planned": ["mouse_move 640 360"]}},
  {"cmd_id": "0002", "ok": false, "at": 2.5, "error": "stale_target"}
]}}
```

`observed.via` — из `x-observed-via`: `ax-press`, `ax-focus`, `ax-insert`, `ax-value`,
`ax-confirm`, `pid-events`, `hid-events`, `dry-run`, `noop`, `overlay`.

### 3.9 Подтверждения опасных действий (Confirmations)

Brain посылает `confirm.request` (обычно перед quit/close-шорткатами при `confirmations: true`,
а также по риску safety-gate):

```json
{"type": "confirm.request", "id": "e_9", "session": "s_1", "ts": 41.2,
 "data": {"confirm_id": "0004", "cmd_id": "0004", "summary": "press return (send)", "countdown_s": 60}}
```

UI показывает pill с countdown (macOS: «Press Send in 3 s» — узел графа
`assets_freefall_app_confirm_light_countdown_autoproceed`), кнопки **Cancel / Now**.
Таймаут подтверждения = отказ (правило протокола).
Ответ:

```json
{"type": "confirm.reply", "data": {"confirm_id": "0004", "approved": false}}
```

- **Таймаут = отказ.** Клиент без UI отклоняет всё.
- Отказ → brain не отправляет строку (и, возможно, шлёт `computer.safety.finished` c `withdrawn`).

### 3.10 Скриншоты: захват, client.state, Private mode

Capture-цикл клиента:

1. Захват кадра (Windows: `Windows.Graphics.Capture` monitor item или по одному item
   на каждое окно target, композит на чёрном; D3D11 staging readback; WIC JPEG).
2. Обрезка/даунскейл (длинная сторона → 1920), `seq++`.
3. Бинарный кадр kind=1 + текстовый `media.frame.meta` с тем же `seq`.
4. Gate: не слать одинаковые кадры без изменений (macOS `FrameGate.swift`),
   в Live — по fps-бюджету (`live.state.fps`).

`client.state` (отправлять при изменении):

```json
{"type": "client.state", "data": {
  "held": ["ctrl"],
  "frontmost_app": "notepad",
  "frontmost_bundle": null,
  "pointer": {"x": 600, "y": 400},
  "drive_consent": true,
  "ax_focus": {"role": "button", "title": "Search", "context": "Directory", "after_cmd": "0007"},
  "frames_held": "cannot hide password field",
  "frames_held_since": 12.5
}}
```

- `held[]` — зажатые агентом клавиши/кнопки (для nack при Esc×2).
- `frontmost_app` — **только** имя target (или null); чужие имена не уходят.
- `frontmost_bundle` — macOS-only (bundle id); на Windows — null/опустить.
- `frames_held` — клиент держит все кадры ~2 с, потому что не может спрятать password-поле
  или нет Accessibility-доступа: brain не начинает турн, Live не действует, пока не уйдёт и
  не придёт свежий кадр.
- Private mode: `capture: "app"` + `target_app`; биндинг = pid + время создания процесса
  (`OpenProcess` + `GetProcessTimes`); fail-closed (нет окна/чужой кадр/pid переиспользован →
  захват остановлен навсегда).

### 3.11 Аудио: Push-to-Talk, STT, voice_out, on-device fallback

**Push-to-talk (PTT):**

1. Глобальный хоткей «talk» (macOS: ⌃Space по умолчанию; ⌃⇧Space если macOS держит ⌃Space;
   на Windows аналог — например Ctrl+Space, конфиг через Settings > Shortcuts).
   Удержание = запись, отпускание = конец.
2. Пока зажат: индикатор микрофона (UI), бинарные кадры kind=2 (PCM16 24 kHz mono)
   + `media.frame.meta` не нужен (аудио отдельно от screen seq — у аудио свой `seq`).
3. Отпущен → `input.audio.end` (`{}`).
4. Brain-сторона STT (`audio/stt.py`): облачный STT настроенного провайдера или `whisper-local`
   (loopback whisper-server, `--stt whisper-local`, `FREEFALL_WHISPER_LOCAL_BASE_URL=http://127.0.0.1:8178/v1.`).
5. Транскрипт превращается в задачу. Если речевой путь brain'а недоступен —
   `error` c `speech_fallback: true` (напр. `{"code": "audio", "message": "No key for OpenAI speech. See Settings.", "speech_fallback": true}`);
   тогда клиент транскрибирует записанное **on-device** (macOS: Apple speech / whisper-local;
   Windows: свой STT или облачный) и отправляет как `input.text.append` с `spoken: true`
   (шум-теги отбрасываются, stop-слово останавливает, pointer из `input.audio.end` сохраняется;
   не вместе с `replay`/`routine_only`).

**Озвучка (voice_out):** каждая `say`-строка произносится по приходу. Движки:
on-device TTS (macOS AVSpeechSynthesizer; на Windows — Windows RAZ/SAPI через `windows` crate)
и облачный OpenAI-голос (стрим PCM, kind=3 кадры, старт с первого чанка). Off по умолчанию.
`stop()` глушит оба движка (talk-шорткат, Esc). Capability `voice.out` — клиент умеет играть голос.

**Live-голос:** `live.start {provider, speak}` — live-модель слышит и говорит;
`live.state/audio_rate`, кадры kind=3, транскрипты `live.transcript`, активность
`live.activity` (включая `interrupted`). `voice_local: true` в `session.created` → Live запрещён.

### 3.12 Live-режим (стриминг-сессия с live-моделью)

```json
{"type": "live.start", "data": {"provider": "gemini-live", "speak": true}}
```

Далее brain шлёт `live.state {on: true, provider, fps, audio_rate}`, клиент льёт кадры
(по fps) и аудио (если mic открыт), brain отвечает `live.transcript` (role user/agent, final?),
`live.activity` (who/active/interrupted — пользователь заговорил → агент смолк),
`ink.draw` (упрощённые пометки на экране live-модели), `say`. Стоп: `live.stop` или disconnect.
Провайдеры live: `providers/gemini_live.py`, `providers/openai_realtime.py`, `live/` (agent,
interactions, resolve). Capability `live` в `session.create`.

### 3.13 Accessibility: ax.query / ax.result / ax.elements

Две ветки:

1. **Запрос-brain'а** (capability `ax.query`): brain → `ax.query {query_id, app?}`;
   клиент отвечает `ax.result {query_id, app?, elements[], windows[], frame[]}`.
   В сессии с target — только элементы target; без target — frontmost-приложения.
2. **Таблица элементов** (capability `ax.elements`, только привязанный клиент):
   клиент сам шлёт `ax.elements {table, frame_seq, frame, elements[] ≤150, truncated?, unchanged?}`.
   Элементы привязаны к кадру (`frame_seq`) — команды `press #N` ссылаются на таблицу.

`AXElement`: `{n, role, title?, label?, placeholder?, id?, value?, enabled, help?, ancestor?,
dialog?, layer?: menu|popover|sheet|dialog, x, y, w, h}`. Secure-поля **никогда** не в таблице.
`layer` — открытое меню/popover/sheet поверх приложения, перечисляется первым.

Windows-реализация: `clients/windows/src/uia.rs` — `IUIAutomation`,
`ElementFromHandleBuildCache` на окнах target, один cache-запрос (control view, subtree),
`to_ax` маппит в AXElement; `IsPassword` кэшируется, value читается только у не-password полей;
`plan_act` выбирает паттерн (Invoke/Toggle/SelectionItem/ExpandCollapse/Value.SetValue/SetFocus).

### 3.14 Draw (x-draw) — статус Windows

Полная рисовалка brain'а (только клиентам с capability `draw`): `box/circle/ellipse/line/arrow/
stroke/step/label/card/text/pen/marker/erase/clear/answer` + опции `@id`, `color=NAME|#RRGGBB[AA]`,
`keep`, `icon=`, `width=1..24`, `speed=`, `straight`; лимиты brain: 12 строк/турн, 24/10 с,
8 kept, 2 answer-карточки/турн; клиент: ≤24 рисунков на экране, 8 kept (`draw_limit`),
никогда над secure-полем (`draw_secure_field`), выключено пользователем (`draw_paused`).
`draw.visible` — клиент включает свой draw-слой в отправляемые кадры (модель видит свои пометки).
Пользователь: один Esc — очистить всё (`draw.event cleared`), клик по контуру/лейблу/крестику —
убрать рисунок, контекстное меню — стереть всё; рисунки на окне/элементе следуют за ним
(`draw.event moved`).

**Windows и Linux: TODO** (`x-todo.windows`): клиент не шлёт `draw`, brain присылает ему только
`point` и четыре v1-строки (`circle X Y R`, `arrow X1 Y1 X2 Y2`, `highlight X Y W H`, `clear`),
которые клиент ack'ает как «без ввода» (`observed.via: overlay`... фактически noop).
**В нашем GUI-плане:** draw-слой — отдельный спринт после MVP (нужен transparent always-on-top
окно-оверлей на каждый монитор + рендер + follow-окна + `draw.event`).

### 3.15 Routines, memory.set, answer.insert

- **Routines** (capability `routines`): клиент с локальными именованными рутинами объявляет
  `routines` в `session.create`, ждёт `session.created.routines == true`, шлёт `routines.set`
  (замена на эту сессию; пустой список — очистить). Регистрация не запускает задачу.
  `RoutinePlan`: `{request ≤512, target ≤256, steps[1..40]}`, шаг: `{action: press|focus|type|plan,
  role, label?, word?}` (word — 1-based слово исходного запроса для type). Пользователь говорит/печат
  `run <name>` в том же target; явная кнопка Run → `input.text.append {routine_only: true}`
  (отказ вместо трактовок имени как нового запроса). В Private mode успешная пользовательская задача
  может принести `routine`-кандидат в `task.updated` — предлагать на ревью, никогда не сохранять
  автоматически. Никаких element-номеров, координат, значений полей и raw-typing в рутинах.
- **memory.set** `{text ≤2000}` — локальная память (последние задачи, заявленные предпочтения)
  как контекст планировщика; brain держит в сессии, добавляет в промпт, НЕ кладёт в run-логи;
  пусто — очистить.
- **answer.insert** `{text 1..2000}` — ввести ответ в сфокусированное поле одной type-строкой
  через safety-gate в режиме сессии; whitespace сворачивается, control/format-символы удаляются;
  турн не закончился ok → `error` code `insert`.

### 3.16 Ошибки и nack

`error` (brain → client): `{code, message, speech_fallback?}`. Известные коды:
`dry_run_only` («a scripted model plans in dry-run only»), `missing_key`, `bad_event`
(«Invalid event or busy session»), `audio` (+speech_fallback), `insert`.

`x-client-errors` (значения в `computer.command.results[].error`):
`stale_target`, `no_frame_mapping`, `no_target_app`, `off_target_window`, `off_target_element`,
`element_disabled`, `background_focus`, `bad_command`, `draw_limit`, `draw_secure_field`, `draw_paused`.

`computer.input.nack`: `{scope: user-input|escape|permission, cmd_ids[], released[]}` —
клиент сообщает, что ввод отпущен (Esc×2, takeover пользователя, потеря hooks, выход).

### 3.17 Полная последовательность типичной задачи (dry-run, Windows)

```text
клиент                          brain
  │  TCP connect 127.0.0.1:8765   │
  │  (или probe /v1/freefall-probe, close 1008 "expected /v1/session")
  │── WS upgrade /v1/session ────►│
  │── session.create ────────────►│  (mode=dry-run, platform=windows,
  │                               │   capture=screen, owner_proof=HMAC)
  │◄── session.created ───────────│  (+owner_proof=HMAC, provider, decider, stt)
  │── media.frame.meta(seq=1) ───►│
  │◄─ binary kind=1 JPEG ────────►│  (направление client→brain; заголовок 13 байт)
  │── input.text.append ─────────►│  {"text": "open notepad and type hello"}
  │◄── task.updated ──────────────│  {task_id: 1, state: active, title, origin: user}
  │◄── computer.label.updated ────│  {label: "Thinking"}
  │◄── computer.safety.started ───│  {cmd_id, target?{x,y}}   (overlay летит к точке)
  │◄── computer.safety.finished ──│  {cmd_id, outcome: allow}
  │◄── computer.commands ─────────│  {cmds: [{cmd_id: "0001", line: "click 640 360", ...}, ...]}
  │   (dry-run: ничего не публикуем)
  │── computer.command.results ──►│  {results: [{cmd_id: "0001", ok: true, at, observed:{via:"dry-run"}}]}
  │◄── say ───────────────────────│  {text: "This is a dry run."}  (TTS/озвучка)
  │◄── task.updated ──────────────│  {state: done, origin: user}
  │◄── computer.label.updated ────│  {label: "Listening"}  (клиент сбрасывает pending)
  │◄── clock.report ──────────────│  {cmd_id, obs/net/inf/line/disp/app/fb}
```

С confirm-ём в середине: `confirm.request` → UI pill countdown → `confirm.reply` →
(approved) `computer.commands` / (denied|timeout) — ничего, возможно `safety.finished withdrawn`.

---

## 4. UI-сценарии macOS-версии (что портируем)

Источники: `app/Sources/FreefallApp/`, `app/Sources/FreefallClient/`, `app/Sources/FreefallCore/`.
Скриншоты — `assets/freefall-app-*.png` (узлы графа `assets_freefall_app_*`).

### 4.1 Плавающий Command Box (popover + floating)

- `FreefallCore/CommandBox.swift` — логика презентации: **popover** от иконки в menu bar,
  если иконка видна, на своём экране и не под нотчем; иначе **floating window**
  (MacBook с notch + полный menu bar; открытие из глобального шортката, из Dock/Finder/Spotlight,
  повторное открытие Freefall). `CommandBox.maxHeight` — максимум по высоте экрана.
- `FreefallApp/PopoverView.swift` — ширина 360: header (brand, статус «Waiting for you» /
  «Listening» / … с цветной точкой, gear настроек), поле «Ask Freefall to do something»
  с чипом шортката (^Space), круглая оранжевая кнопка микрофона (PTT), segmented control
  режимов **Dry-run / Background / Drive** (Drive greyed без consent), подпись под режимом
  («Works inside the target app. Your pointer stays put.»), карточка текущей задачи «Now»
  (title, таймер, красная Stop), таймлайн шагов с галочками/статусами и длительностями
  («Heard "search for Jev" 0.9 s», «Clicked the search field 1.1 s», «Press Search in 3 s»),
  talk-шорткат словами под полем.
- Протокол: input → `input.text.append`; статус → `computer.label.updated`;
  шаги → `task.updated` (notes) + `clock.report`; confirm → pill в оверлее.

### 4.2 Overlay: отрисовка кликов, рамок, рисунков

- `FreefallClient/UI/Overlay.swift` — на **каждый экран** прозрачный NSPanel уровня
  screen-saver, click-through везде кроме pill (stop/cancel/now): mouse events включаются
  только под курсором на pill. Никогда не активирует Freefall. `sharingType = .none` —
  оверлей не попадает в захват экрана, пока пользователь явно не позволит модели видеть Freefall.
- `UI/DrawLayer.swift` + `UI/DrawShots.swift` + `FreefallCore/Draw.swift`, `DrawGeometry.swift` —
  рендер: метки (шрифт 12.5 semibold + «F»-диск Freefall 14pt перед каждой нарисованной словом,
  чтобы нарисованное не отличалось от системного), карточки (note/answer, ширина 260/380,
  header «Freefall» 20pt), badge-шаги (26pt), close-крестик (18pt), answer-карточка ≤420pt high,
  markdown в answer. Клик по контуру/лейблу/крестику убирает рисунок; follow-окно/элементу.
- `computer.safety.started` c `target` — оверлей «летит» к точке, пока gate решает;
  `withdrawn` — возвращается обратно.
- **Windows-аналог:** transparent + always-on-top + click-through окно (Tauri: `transparent: true`,
  `alwaysOnTop: true`, `decorations: false`, WS_EX_TRANSPARENT через `windows` crate или
  `set_ignore_cursor_events` Tauri), рендер кликов/рамок — canvas/SVG поверх.

### 4.3 Состояния и индикаторы (Buddy, статус-пилюля, микрофон)

- `FreefallClient/UI/BuddyModel.swift`, `BuddyViews.swift` — «капля» Freefall (оранжевый
  градиентный teardrop с белой обводкой), которая **следует за курсором** в idle.
- `assets/freefall-app-states-dark.png` (узлы `assets_freefall_app_states_dark_*`) — 7 состояний:
  **idle** (чистая капля, «Follows your cursor»), **listening** (концентрические мидные кольца,
  «Rings follow your voice», pill: orange dot + «Listening» + stop), **thinking** (shimmer,
  «Thinking»), **working** (motion trail, «Flies, leaves a trail»), **paused** (янтарная капля
  с pause-барами, «Paused»), **error** (красно-розовая с «!», один shake + Plain words,
  например «Can't find Search»), **done** (оранжевая с «✓», «Landed, verified»).
  Цветовой код: orange=активно, amber=пауза, red=ошибка, green-dot=успех.
- Статус-пилюля HUD: тёмная капсула под маскотом: цветная точка + bold-лейбл + квадратная
  stop-кнопка; есть у всех активных состояний, нет у idle.
- Индикатор микрофона: кольцо/подсветка кнопки микрофона пока capture идёт; «Listening»
  показывается как listening **только** когда микрофон реально пишет (иначе idle).
- Протокол: `computer.label.updated` (Listening/Thinking/Working/Paused/Waiting for you/Idle),
  `client.state.held`, `live.activity` (кто говорит), PTT-состояние — локальное.

### 4.4 Онбординг

- `FreefallApp/OnboardingView.swift` (720×700, скрытый title bar) + `OnboardingAgentStep.swift`,
  `OnboardingVoiceStep.swift`, `OnboardingRender/Style/Art.swift`. FreefallCore `OnboardingFlow`
  держит порядок и гейты.
- Три шага: **Agent** (провайдер/модель/ключ), **Permissions** (разрешения ОС), **Voice**
  (talk-шорткат + STT), затем опциональный **practice run**.
- Гейты: ничего не захватывается/не отправляется, пока disclosure не принят для всех получателей
  данных (`AppState.connect()` отказывает сам); Skip не проходит disclosure и permissions;
  единственное, что может отправить (dry-run на своём экране), требует consent в моменте.
  Прерванный онбординг resumes с той же страницы (`OnboardingFlow.resume`).
- `OnboardingArt.swift` — иллюстрации; `ChatGPTPlanOption.swift` — опция ChatGPT-плана.

### 4.5 Настройки (провайдеры/модели/голос/шорткаты/privacy)

- `FreefallApp/SettingsView.swift` — 700×520, sidebar + grouped forms, панели:
  **General** (режим, brain URL, запуск при логине), **Voice** (движок TTS system/openai,
  STT, голос, microphone permission), **Models** (провайдер/модель/ключ — Keychain),
  **Safety** (confirmations, killswitch), **Shortcuts** (запись шорткатов, `ShortcutRecorder.swift`),
  **Privacy** (app notes, disclosure), **About** (версии, «Copy a report»).
- Провайдеры (`FreefallCore/BrainLaunch.swift::providers`): **OpenRouter** (`OPENROUTER_API_KEY`),
  **OpenAI** (`OPENAI_API_KEY`), **Anthropic** (`ANTHROPIC_API_KEY`), **Gemini** (`GEMINI_API_KEY`),
  **DeepSeek** (`DEEPSEEK_API_KEY`), **Local** (Ollama, без ключа), **ChatGPT** (план через браузер,
  `ChatGPTPlan.swift`), **Demo** (`fake` — скриптованный, только dry-run).
- Смена провайдера/модели/ключа → `SettingsChange`: nothing / reconnect (чужой brain) /
  restart (свой brain перезапускается с новыми ключами).
- Хранение ключей macOS — Keychain (`KeychainDraft.swift`, `KeychainWrite.swift`, `SecureFieldMask.swift`);
  Windows-аналог — Credential Manager DPAPI (`windows` crate: CredWriteW) или env/config-файл.
- Конфиг brain'а: `FREEFALL_*` env + config-файл; локальные серверы (Ollama/LM Studio/vLLM)
  обнаруживаются (`cli.py::_local_servers`).

### 4.6 История задач

- `FreefallApp/HistoryView.swift` — 780×520: задачи по дням (**Today / Yesterday / Earlier**),
  поиск по title (localizedCaseInsensitive), у каждого действия — **шесть часов**
  (See, Send, Think, Act, App, Check — из `clock.report`: obs/net/inf/line/disp/app/fb).
- Протокол: `task.updated` (state/title/notes/origin), `clock.report`; replay задачи →
  `input.text.append {replay: true}` (origin model, не запоминается).

### 4.7 Диагностика: doctor и «Copy a report»

- `freefall doctor` (brain CLI): проверяет brain на 127.0.0.1:8765 (`_port_open`), локальные
  OpenAI-совместимые серверы (ollama/lmstudio/vllm с количеством моделей), ключи провайдеров,
  whisper-local, dexter pointer lane, STT-конфиг; печатает отчёт (`print_report`).
- `FreefallCore/DiagnosticReport.swift` — «Copy a report» для issue: **никогда** не содержит ключ,
  текст запроса или содержимое экрана. Facts: версии, ОС, выбранная модель, режим, capture mode,
  провайдер+модель, состояние ключа («saved»/«missing»/«not-needed»), brain, permissions,
  последняя задача (state, mode, число шагов, длительность — **не title**); из логов brain'а —
  только allowlist форм строк (startup, task status, provider/PTT errors, Python tracebacks)
  с redact ключей, стёртым цитируемым текстом, укороченной home-папкой; остальные строки — счётчиком.
- `FreefallApp/SelfTest.swift` — self-test приложения.

### 4.8 Системный трей и глобальные шорткаты

- Menu bar иконка + popover/floating Command Box; tray-меню (Settings, History, Quit).
- `FreefallCore/Shortcuts.swift` — глобальный шорткат = одна клавиша + модификаторы
  (Carbon `RegisterEventHotKey` на macOS); правила: дефолты, отображение, конфликты
  (talk-шорткат ≠ шорткат Command Box; ⌃Space занят macOS для смены раскладки → предупреждение).
- `main.swift:493` — глобальный хоткей с press/release для PTT через Carbon.
- **Windows-аналог:** `tauri-plugin-global-shortcut` (RegisterHotKey) для Command Box/talk;
  Esc×2 и takeover — low-level hooks `WH_KEYBOARD_LL`/`WH_MOUSE_LL` (уже есть в
  `clients/windows/src/hooks.rs`), никогда не глотая ввод; события Freefall помечены
  `EVENT_TAG` в `dwExtraInfo` и игнорируются.

### 4.9 Прочие macOS-сценарии

- **ShareView** — шаринг экрана/окна (что именно видит модель).
- **UpdateController / UpdateCheck / UpdateInstall** — автообновление (Sparkle-подобный поток;
  `update_keys.json` в brain).
- **Companion / CompanionNotice** — companion-окно и уведомления.
- **OnDeviceSpeech** — on-device STT fallback для PTT (whisper-local на этой машине).
- **InputTap / InputArbiter** — listen-only CGEventTap: пользовательский ввод во время работы
  агента = stop/NACK/takeover; Esc×2 = стоп всего + очистка рисунков + тишина.
- **KeyboardLayout** — маппинг раскладки для печати (Windows: `VkKeyScanExW` уже в `keys.rs`).
- **OwnWindows** — отметка своих окон (оверлей не захватывается, не кликабелен чужим).
- **FrameGate** — пропуск одинаковых кадров; **Capture** — захват; **Displays** — мониторы.
- **Elements / ElementTable / ElementContext** — таблицы элементов и их контекст.
- **Mapping / Keys / KeyCheck** — маппинг клавиш, проверка доступности ввода.
- **Safety / SeenCommands** — клиентская сторона safety (deny-правила, повторный guard).
- **AppNotes** — per-app заметки пользователя (в промпте, если `app_notes: true`).
- **Memory** — локальная память (`memory.set`).
- **OpenTarget / ControlPermission / PermissionAdvance** — открытие target и разрешения ОС
  (Windows: нет аналога macOS TCC, но microphone/capture permission — отдельная тема).

---

## 5. Что уже готово в `freefall-windows` (Rust CLI) — переиспользуемо в GUI

Из `clients/windows/README.md` и исходников (`clients/windows/src/`):

| Возможность | Файл | Windows API | Статус |
|---|---|---|---|
| Identity процесса, список окон | `winlist.rs` | `OpenProcess`+`GetProcessTimes` (exited — отказ), `EnumWindows`, `IsWindowVisible`, `IsIconic`, `DWMWA_CLOAKED`, `DWMWA_EXTENDED_FRAME_BOUNDS` | ✅ готово, тесты на любой ОС |
| Захват full-screen | `frame.rs` | `Windows.Graphics.Capture` monitor item, D3D11 staging readback, WIC JPEG; crop, fit 1920 | ✅ |
| Захват Private mode | `frame.rs`, `winlist.rs` | по одному capture item на окно target, композит на чёрном; нет окна — нет кадра; paint order | ✅ |
| Accessibility | `uia.rs` | `IUIAutomation`, `ElementFromHandleBuildCache` (control view, subtree), `to_ax`, rect mapping, re-locating | ✅ |
| Secure fields | `uia.rs` | `IsPassword` кэш; value только у не-password; password-поле никогда не действует по элементу | ✅ |
| Act, background | `uia.rs`, `background.rs`, `winlist.rs` | Invoke/Toggle/SelectionItem/ExpandCollapse/Value.SetValue/SetFocus; raw-строки как сообщения в окна target (`WindowFromPoint` сверка; focus window → caret → active → topmost); курсор не двигается | ✅ |
| Act, drive | `keys.rs` | `SendInput` + `EVENT_TAG` в `dwExtraInfo`; печать 1 символ/вызов с 15 мс паузой (#939); brain отклоняет Drive `type` >1000 симв.; stop-линия при user key/scroll/lost hooks/held modifier/чужом окне впереди; отказ при зажатых Shift/Ctrl/Alt/Win; пунктуация через `VkKeyScanExW` | ✅ код готов, **но CLI отказывает `--mode drive`** (нет consent UI, TODO `core/runner.rs`) |
| Held keys/buttons | core `plan::Held`, `keys.rs` | отпустить на Esc×2, takeover, `release all`, обрезанный SendInput, выход; nack перечисляет released | ✅ |
| Esc×2, takeover | `hooks.rs` | `WH_KEYBOARD_LL` + `WH_MOUSE_LL` на своём потоке, не глотают ввод; poll между сообщениями brain и перед каждой командой; failure hooks-цикла = как Esc×2 | ✅ |
| Запуск brain | `brain.rs` | bundled python, `python -I -B -m freefall.cli serve --host H --port P --only-named-hosted`, `FREEFALL_EXIT_WITH_APP=1`, `FREEFALL_OWNER_TOKEN`, START_WAIT 60 с, 200 строк логов в ошибку | ✅ |
| Owner handshake | `core/owner.rs` | nonce+HMAC proof, «brain not verified» до proof | ✅ |
| Per-monitor DPI v2 | (manifest) | физпиксели, scale 1; монитор = экран с большей частью окна target | ✅ |
| `--private APP` | CLI | bind по exe-имени; отказ WindowsTerminal (табы = чужие программы) и ApplicationFrameHost (рисует фрейм всех Store-приложений); Store-приложения — по своему exe | ✅ |
| Probe чужого brain | `win/probe.rs` | `/v1/freefall-probe` → 1008 «expected /v1/session» | ✅ |
| Fixture-приложение | `src/bin/fixture.rs` | Win32 окно: Name field, Password field (секрет), button — для e2e | ✅ |
| e2e на реальном Windows | `tests/e2e_windows.rs` | `FREEFALL_WINDOWS_E2E=1` на windows-latest CI | ✅ |
| MSI-паковка | `packaging/build-msi.ps1` | WiX 5, embeddable Python (подписанный, hash-locked), `freefall-brain.cmd`, `freefall.cmd`, Start menu, check_msi.py | ✅ |

**Чего в CLI нет (и что даёт GUI):** Command Box/overlay/онбординг/настройки/история/трей/
doctor-UI, consent UI для Drive, draw-слой, голосовой UI (PTT-кнопка, индикатор),
live-режим UI, share-view, автообновление. CLI-раннер (`core/runner.rs`) при этом готов
принять GUI как второй frontend: сессия, safety, privacy, fakes, owner — всё в `clients/core/`.

---

## 6. Gap-анализ для `freefall-win-gui`

| # |Gap | Источник в macOS | План для Windows GUI |
|---|---|---|---|
| 1 | Command Box (floating window + tray) | PopoverView + CommandBox | Tauri-окно без decoration, always-on-top, позиция у трея/по хоткею |
| 2 | Overlay кликов/рамок | Overlay/DrawLayer/DrawShots | transparent always-on-top окно на монитор, canvas-рендер, click-through |
| 3 | Индикатор состояний (Buddy-капля, pill) | BuddyModel/ states | CSS-анимации состояний (idle/listening/thinking/working/paused/error/done) |
| 4 | PTT-кнопка + индикатор микрофона | Speech/InputTap + Carbon hotkey | `tauri-plugin-global-shortcut` (hold/release) + WASAPI capture (или `windows` crate) → kind=2 кадры |
| 5 | Drive consent UI | consent в AppState | окно согласия + `drive_consent` в session.create/client.state (разблокирует `--mode drive` логику CLI) |
| 6 | Онбординг | OnboardingView + Flow | веб-шаги Agent/Permissions/Voice + disclosure гейт |
| 7 | Настройки провайдеров/моделей | SettingsView + BrainLaunch.providers | список 8 провайдеров, ключи → Credential Manager (DPAPI), restart-логика brain |
| 8 | История + 6 часов | HistoryView + clock.report | хранение task.updated/clock.report локально (SQLite или JSONL) |
| 9 | Doctor / Copy report | cli.py doctor + DiagnosticReport | команда `freefall doctor` + allowlist-лог в UI |
| 10 | Draw-слой | x-draw (macOS-only пока) | спринт после MVP: capability `draw` + `draw.event` |
| 11 | Live UI | live.* события | после MVP: live.start/state/transcript/activity + voice_out |
| 12 | Routines UI | routines.set | после MVP |
| 13 | Share view | ShareView | что видит модель (экран/окно/Private) |
| 14 | Обновления | UpdateController | MSI-обновления / проверка release |

---

## 7. Спецификация каркаса `freefall-win-gui` (Tauri v2 + Rust)

### 7.1 Структура репозитория

```
freefall-win-gui/
├── .gitignore                  # target/, node_modules/, .DS_Store, *.log, upstream-freefall/
├── LICENSE                     # MIT 2026 w00ldzhin + текст upstream MIT
├── README.md                   # RU+EN, атрибуция walidboulanouar/freefall
├── .github/workflows/ci.yml    # cargo check + cargo test на windows-latest
├── docs/
│   ├── WINDOWS_GUI_SPEC.md     # этот документ
│   └── PROJECT_MAP.md          # карта проекта (graphify)
├── package.json                # dev-скрипты (tauri dev/build) — опционально
├── src/                        # frontend: чистый HTML/CSS/JS
│   ├── index.html              # Command Box (основное окно)
│   ├── overlay.html            # overlay кликов/рамок (второе окно)
│   ├── styles.css
│   └── app.js                  # тосты, состояния, invoke-мосты
└── src-tauri/
    ├── Cargo.toml              # tauri v2 + tokio + reqwest + serde + toml +
    │                           #   tauri-plugin-global-shortcut + windows (+ rand, tokio-tungstenite)
    ├── build.rs
    ├── tauri.conf.json         # окна: main (Command Box), overlay; tray; bundle
    ├── capabilities/default.json
    ├── icons/                  # заглушки (сгенерированы)
    └── src/
        ├── main.rs             # тонкий вход
        ├── lib.rs              # run(): state, commands, plugin
        ├── protocol.rs         # конверт, события, медиа-заголовок (serde)
        ├── brain.rs            # BrainSupervisor: порт/probe/запуск/owner/health
        ├── session.rs          # WS-клиент сессии (connect, session.create, event loop)
        ├── config.rs           # TOML-настройки (провайдер, режимы, шорткаты)
        ├── winapi.rs           # DPI v2, мониторы (windows crate)
        └── commands.rs         # #[tauri::command] мосты
```

### 7.2 Rust-модули (назначение каркаса)

- **`protocol.rs`** — serde-типы: `Envelope {type, id?, session?, ts?, data: serde_json::Value}`
  + typed-пэйлоады для MVP-событов (`SessionCreate`, `SessionCreated`, `Commands`, `WireCommand`,
  `CommandResults`, `ConfirmRequest`, `ConfirmReply`, `LabelUpdated`, `TaskUpdated`, `Error`,
  `ClientState`, `FrameMeta`, `InputTextAppend`, `InputNack`); `MediaHeader` — парсинг 13 байт
  (`>BdI`: kind u8 BE, ts f64 BE, seq u32 BE). Тесты: roundtrip примеров из спеки.
- **`brain.rs`** — `BrainSupervisor`: (1) `TcpListener::bind("127.0.0.1:8765")` проверка занятости;
  (2) probe чужого brain (WebSocket upgrade `/v1/freefall-probe`, ждём close 1008 «expected /v1/session»);
  (3) fallback-порты +1..+10; (4) запуск `python -m freefall.cli serve --host 127.0.0.1 --port P`
  с env `FREEFALL_OWNER_TOKEN` (32 байта от `rand`), `FREEFALL_EXIT_WITH_APP=1`, ключами провайдеров
  из конфига; (5) health: TCP-опрос до 60 с; (6) owner-proof: HMAC-SHA256 (нужен `hmac`+`sha2`
  или готовая реализация — в каркасе помечено TODO, MVP: принимать brain как есть);
  (7) остановка: terminate + закрытие stdin. Лог brain'а — в `%LOCALAPPDATA%\Freefall\logs\brain.log`
  с ротацией.
- **`session.rs`** — `tokio-tungstenite` клиент: connect, отправка `session.create`
  (platform: "windows", mode из конфига, capabilities без draw), recv-цикл: текстовые кадры →
  `Envelope` → Tauri `emit` на frontend; бинарные → медиа-хук (заглушка capture-пайплайна).
  События UI → методы (`send_text`, `send_confirm_reply`, `send_command_results`, `send_client_state`).
- **`config.rs`** — `toml`-настройки `%APPDATA%\freefall-win-gui\config.toml`:
  `[brain] url/host/port/auto_start`, `[provider] name/model/key_env`, `[mode] default`,
  `[shortcuts] command_box/talk`, `[ui] theme`. Дефолты + load/save с атомарной записью.
- **`winapi.rs`** — `SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2)`,
  `GetSystemMetrics`/`EnumDisplayMonitors` для списка экранов (через `windows` crate).
  В каркасе — рабочая инициализация DPI + запрос метрик первого монитора.
- **`commands.rs`** — Tauri-команды MVP: `app_version()`, `get_config()/save_config()`,
  `brain_status() -> {running, port, verified, provider}`, `start_brain()/stop_brain()`,
  `send_task(text, mode)`, `confirm(id, approved)`, `set_mode(mode)`, `doctor() -> отчёт`.

### 7.3 Frontend (чистый HTML/CSS/JS)

- **Окно `main` (Command Box):** 360px, без decoration, always-on-top, rounded, тёмная/светлая
  тема; header (статус-точка + лейбл + gear), ask-field + чип шортката, mic-кнопка (PTT),
  segmented режимов (Dry-run/Background/Drive+consent), карточка задачи + таймлайн шагов,
  confirm-pill с countdown (Cancel/Now). Состояния — CSS-классы по `computer.label.updated`.
- **Окно `overlay`:** transparent, click-through (`set_ignore_cursor_events(true)`),
  canvas для кликов-штрихов и рамок; в MVP — только индикатор «летит к цели»
  (safety.started target) и отрисовка выполненных кликов; draw-слой — будущий спринт.
- **Tray:** иконка состояний, меню (Open, Settings, History, Doctor, Quit).
- **app.js:** мост `__TAURI__.core.invoke` + `listen` событий; рендер таймлайна из
  `task.updated`; шесть часов из `clock.report` в History (MVP-задел).

### 7.4 Зависимости `Cargo.toml` (каркас)

```toml
[dependencies]
tauri = { version = "2", features = ["tray-icon", "image-png"] }
tauri-plugin-global-shortcut = "2"
tokio = { version = "1", features = ["rt-multi-thread", "macros", "net", "io-util", "process", "time", "sync"] }
tokio-tungstenite = { version = "0.26", features = ["rustls-tls-webpki-roots"] }
futures-util = "0.3"
serde = { version = "1", features = ["derive"] }
serde_json = "1"
toml = "0.8"
reqwest = { version = "0.12", default-features = false, features = ["json", "rustls-tls"] }
rand = "0.8"            # owner token/nonce (CSPRNG)
log = "0.4"
env_logger = "0.11"

[target.'cfg(windows)'.dependencies]
windows = { version = "0.61", features = [
  "Win32_Foundation", "Win32_UI_HiDpi", "Win32_UI_WindowsAndMessaging",
] }

[build-dependencies]
tauri-build = { version = "2", features = [] }
```

(`windows` используется в `winapi.rs`; остальные — по модулям. Код `session.rs`/`brain.rs`
написан версионно-устойчиво к tungstenite 0.24–0.27: `Message::Text(...into())`,
`text.as_str()`, `bytes.into()` для бинарных, `frame.code == 1008` совместим и с `u16`,
и с `CloseCode`. Версии подобраны под stable-линейку 2026; первый же `cargo check` в CI
подтвердит резолвинг.)

### 7.5 Дорожная карта MVP (для планирования спринтов)

1. **Sprint 0 (этот каркас):** структура, протокол-типы, brain supervisor (без owner-proof),
   WS-сессия, Command Box окно, tray, CI. Критерий: `cargo test` зелёный в CI, окно открывается.
2. **Sprint 1:** capture-пайплайн (переиспользовать/портировать `clients/windows/src/frame.rs`),
   `media.frame.meta` + kind=1 кадры, dry-run цикл задачи end-to-end (task → commands → results).
3. **Sprint 2:** UIA-таблица элементов (`uia.rs`), background-режим, confirm-pill, overlay кликов.
4. **Sprint 3:** PTT (WASAPI + kind=2 + talk-шорткат hold/release), индикатор микрофона,
   STT через brain, on-device fallback.
5. **Sprint 4:** Drive consent UI + разблокировка drive, hooks Esc×2/takeover (портировка `hooks.rs`),
   настройки/история/doctor, owner-proof HMAC.
6. **Sprint 5+:** draw-слой (`draw` capability), live-режим, routines, share-view, обновления,
   интеграция в MSI-паковку upstream (клиент рядом с `freefall-windows`).

---

## 8. Источники

| Тема | Файл(ы) в `upstream-freefall/` |
|---|---|
| Wire-контракт | `protocol/freefall-protocol.v1.json`, `protocol/README.md` |
| Brain: запуск/serve/doctor | `src/freefall/cli.py`, `src/freefall/__main__.py` |
| Brain: WS-сервер, owner | `src/freefall/server/__init__.py`, `server/session.py`, `server/dispatch.py`, `server/routines.py` |
| Brain: провайдеры/decide/safety/audio | `src/freefall/providers/`, `decide/`, `safety/`, `audio/`, `live/` |
| macOS: brain-процесс | `app/Sources/FreefallClient/BrainProcess.swift`, `FreefallCore/BrainLaunch.swift`, `BrainLogs.swift` |
| macOS: WS-клиент | `app/Sources/FreefallClient/BrainConnection.swift`, `ClientSession.swift`, `MediaFrame.swift` |
| macOS: UI | `app/Sources/FreefallApp/{PopoverView,OnboardingView,SettingsView,HistoryView,main}.swift`, `FreefallClient/UI/{Overlay,DrawLayer,DrawShots,BuddyModel,Theme,Flight}.swift`, `FreefallCore/{CommandBox,Shortcuts,DiagnosticReport,Disclosure}.swift` |
| macOS: ввод/звук | `app/Sources/FreefallClient/{InputTap,Speech,OnDeviceSpeech,Capture,FrameGate,InjectedInput,KeyboardLayout}.swift` |
| Windows CLI | `clients/windows/README.md`, `clients/windows/src/{brain,frame,winlist,uia,keys,hooks,background}.rs`, `src/win/*.rs` |
| Rust core | `clients/core/src/{runner,session,transport,lines,plan,safety,privacy,consent,disclosure,owner,media,backend,fakes}.rs` |
| Rust protocol | `clients/protocol/src/` (lib.rs, brain.rs), `clients/protocol/tests/spec.rs` |
| Тесты протокола | `tests/test_protocol_spec.py`, `clients/core/tests/spec.rs`, `app/Tests/ProtocolSpecTests.swift` |
| Граф архитектуры | `graphify-out/graph.json`, `graphify-out/GRAPH_REPORT.md`, `PROJECT_MAP.md` |
