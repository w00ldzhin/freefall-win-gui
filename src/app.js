// freefall-win-gui — мост frontend ↔ Rust (Tauri commands + events).
// Чистый JS, без фреймворков. Использует window.__TAURI__ (withGlobalTauri: true).
//
// TODO(sprint-0): app_version/get_config/brain_status/start_brain/send_task —
//   подключить к реальным командам src-tauri/src/commands.rs.
// TODO(sprint-1): события brain → UI (computer.label.updated, task.updated,
//   computer.commands, confirm.request, clock.report) через window.__TAURI__.event.listen.

"use strict";

const tauri = window.__TAURI__ || null;

// This script serves both windows: the Command Box (index.html) and the
// transparent overlay (overlay.html, marked with data-window="overlay").
const IS_OVERLAY = document.body?.dataset?.window === "overlay";

const $ = (id) => document.getElementById(id);

// ── состояния из computer.label.updated (protocol: LabelUpdated) ──
// Цвет точки = BuddyState.dot / header statusText (Theme.swift):
// idle→landed, listening/thinking/working→canopy, waiting/paused→hold,
// error→cutaway, done→landed.
const STATE_CLASS = {
  Idle: "",
  Listening: "listening",
  Thinking: "thinking",
  Working: "working",
  Paused: "paused",
  "Waiting for you": "waiting",
  Error: "error",
  Done: "done",
};

function setLabel(label) {
  const dot = $("status-dot");
  const text = $("status-label");
  if (dot) dot.className = "status-dot " + (STATE_CLASS[label] ?? "");
  if (text) text.textContent = label;
}

// ── автоподстройка размера окна (main) под карточку ───────────────────────
// Окно создаётся с фиксированным размером (tauri.conf.json); контент меняет
// высоту (секция «Now», плашка ошибки, таймлайн шагов) — окно идёт за ним
// точно: setSize под offsetWidth/offsetHeight карточки .command-box (логические
// px, без внешних отступов вокруг карточки — рамка и скругление по краю окна).
// getCurrentWindow/LogicalSize берутся из глобального бандла @tauri-apps/api
// (withGlobalTauri: true — сборщика нет, это тот же API, что
// @tauri-apps/api/window + @tauri-apps/api/dpi).
let fitScheduled = false;
let lastFitHeight = 0;

function fitWindowToContent() {
  const box = $("command-box");
  const t = window.__TAURI__;
  if (!box || !t?.window?.getCurrentWindow || !t?.dpi?.LogicalSize) return;
  if (fitScheduled) return; // всплеск изменений — один пересчёт на кадр
  fitScheduled = true;
  requestAnimationFrame(async () => {
    fitScheduled = false;
    try {
      const win = t.window.getCurrentWindow();
      // Точно размер карточки: offsetWidth/offsetHeight уже в логических px
      // (scaleFactor не нужен), внешних отступов у .command-box нет.
      const width = box.offsetWidth;
      // Окно не должно уезжать за экран: потолок — доступная высота.
      const max = Math.max(200, (window.screen?.availHeight || 1080) - 16);
      const height = Math.min(Math.max(box.offsetHeight, 120), max);
      if (Math.abs(height - lastFitHeight) < 2) return; // без петель ресайза
      lastFitHeight = height;
      await win.setSize(new t.dpi.LogicalSize(width, height));
    } catch (err) {
      console.warn("fitWindow:", err);
    }
  });
}

function bindAutoFit() {
  if (IS_OVERLAY) return;
  const box = $("command-box");
  // Любое изменение контента (появление/скрытие «Now», баннера ошибки,
  // рост таймлайна) меняет размер панели — окно подстраивается. Модалки
  // (consent/confirm) — position:fixed, высоту контента не меняют.
  if (box && typeof ResizeObserver !== "undefined") {
    new ResizeObserver(fitWindowToContent).observe(box);
  }
  window.addEventListener("load", fitWindowToContent);
  if (document.fonts?.ready) document.fonts.ready.then(fitWindowToContent);
  fitWindowToContent();
}

// ── плашка ошибки (сбой start_brain / send_task) ───────────────────────────
// Компактный баннер под полем ввода: вместо голого «brain: not running» в
// футере сразу видно причину (не найден Python, нет API-ключа, brain не
// запущен) и кнопку «Открыть диагностику».
function showErrorPlate(text) {
  const plate = $("error-banner");
  if (!plate) return;
  const msg = $("error-text");
  if (msg) msg.textContent = String(text || "Неизвестная ошибка");
  plate.hidden = false;
  fitWindowToContent(); // плашка меняет высоту контента
}

function hideErrorPlate() {
  const plate = $("error-banner");
  if (!plate || plate.hidden) return;
  plate.hidden = true;
  fitWindowToContent();
}

function openDiagnostics() {
  if (!tauri) return;
  // Окно «Настройки и диагностика» → вкладка «Диагностика» (run_doctor).
  tauri.core
    .invoke("show_window", { label: "settings", tab: "doctor" })
    .catch(console.warn);
}

// ── инициализация ─────────────────────────────────────────
async function init() {
  if (!tauri) {
    // Запуск в обычном браузере (разработка вёрстки) — без Rust-бэкенда.
    setLabel("Idle");
    const v = $("version");
    if (v) v.textContent = "dev (no tauri)";
    return;
  }
  try {
    const version = await tauri.core.invoke("app_version").catch(() => "0.1.0");
    const v = $("version");
    if (v) v.textContent = "v" + version;

    const status = await tauri.core.invoke("brain_status");
    renderBrainStatus(status);
    loadTargetApps();
    loadDriveConsent();
    loadHotkeyChip();
    // Список целей свежий, когда пользователь готов его выбирать.
    $("target-input")?.addEventListener("focus", loadTargetApps);
    // Статус brain мог измениться вне приложения (ручной freefall serve,
    // упавший brain): обновляем при возврате фокуса окну.
    window.addEventListener("focus", () => {
      tauri.core
        .invoke("brain_status")
        .then(renderBrainStatus)
        .catch(() => {});
    });
  } catch (err) {
    console.warn("init:", err);
  }
}

// Чип шортката в шапке: глобальный шорткат Command Box из config.toml.
async function loadHotkeyChip() {
  if (!tauri) return;
  try {
    const config = await tauri.core.invoke("get_config");
    const chip = $("hotkey-chip");
    const shortcut = config?.shortcuts?.command_box;
    if (chip && shortcut) chip.textContent = shortcut;
  } catch (err) {
    console.warn("get_config (hotkey chip):", err);
  }
}

function renderBrainStatus(status) {
  const el = $("brain-state");
  if (!el || !status) return;
  el.textContent = status.running
    ? `brain: ws://127.0.0.1:${status.port}${status.verified ? " (verified)" : ""}`
    : "brain: not running";
}

// ── отправка задачи (input.text.append) ───────────────────
// Таймер «Now» (macOS TimelineView 0.25s):elapsed = M:SS от старта задачи.
let taskStartTs = null;
let taskTimerInterval = null;

function formatElapsed(totalSec) {
  const s = Math.max(0, Math.floor(totalSec));
  return Math.floor(s / 60) + ":" + String(s % 60).padStart(2, "0");
}

function startTaskTimer() {
  stopTaskTimer();
  taskStartTs = Date.now();
  const el = $("task-timer");
  if (el) el.textContent = "0:00";
  taskTimerInterval = setInterval(() => {
    const t = $("task-timer");
    if (t && taskStartTs !== null) {
      t.textContent = formatElapsed((Date.now() - taskStartTs) / 1000);
    }
  }, 250);
}

function stopTaskTimer() {
  if (taskTimerInterval) {
    clearInterval(taskTimerInterval);
    taskTimerInterval = null;
  }
}

async function sendTask() {
  const input = $("ask-input");
  const text = input?.value?.trim();
  if (!text || !tauri) return;
  const mode = document.querySelector(".mode-btn[aria-checked='true']")?.dataset.mode || "dry-run";
  const target = $("target-input")?.value?.trim() || null;
  try {
    await tauri.core.invoke("send_task", { text, mode, targetApp: target });
    input.value = "";
    hideErrorPlate();
    $("task-card").hidden = false;
    $("task-title").textContent = text;
    startTaskTimer();
    setLabel("Thinking");
  } catch (err) {
    setLabel("Error");
    // Причина — в плашку под полем ввода: таймлайн лежит внутри секции
    // «Now», которая при неудачной отправке остаётся скрытой.
    showErrorPlate(err);
  }
}

// ── список целей привязки (list_target_apps) ──────────────
async function loadTargetApps() {
  if (!tauri) return;
  try {
    const apps = await tauri.core.invoke("list_target_apps");
    const list = $("target-apps");
    if (!list || !Array.isArray(apps)) return;
    list.innerHTML = "";
    for (const app of apps) {
      const opt = document.createElement("option");
      opt.value = app.name;
      opt.label = app.title ? `${app.name} — ${app.title}` : app.name;
      list.appendChild(opt);
    }
  } catch (err) {
    console.warn("list_target_apps:", err);
  }
}

// ── события агента (Tauri-эмиты из session router) ────────
function bindAgentEvents() {
  const t = window.__TAURI__;
  if (!t?.event?.listen) return; // вёрстка в обычном браузере

  t.event.listen("agent:label", (e) => {
    setLabel(e.payload?.label || "Idle");
  });

  t.event.listen("agent:task", (e) => {
    const task = e.payload;
    if (!task) return;
    $("task-card").hidden = false;
    $("task-title").textContent = task.title || "—";
    if (task.state === "active") startTaskTimer();
    if (task.state === "done") {
      stopTaskTimer();
      setLabel("Done");
    }
    if (task.state === "stopped") {
      stopTaskTimer();
      setLabel("Paused");
    }
  });

  // Запланированные шаги (computer.commands → executor).
  t.event.listen("agent:planned", (e) => {
    renderPlanned(e.payload || []);
  });

  // Результаты исполнения (computer.command.results).
  t.event.listen("agent:results", (e) => {
    renderResults(e.payload || []);
  });

  t.event.listen("agent:say", (e) => {
    addStep("say", e.payload?.text || "");
  });

  t.event.listen("agent:error", (e) => {
    setLabel("Error");
    const text = `${e.payload?.code || "error"}: ${e.payload?.message || ""}`;
    // Если секция «Now» скрыта, таймлайн невидим — ошибка уходит в плашку
    // под полем ввода.
    if ($("task-card")?.hidden) showErrorPlate(text);
    else addStep("error", text);
  });

  t.event.listen("agent:state", (e) => {
    const st = e.payload;
    const el = $("brain-state");
    if (el && st?.provider) {
      el.textContent = `brain: ${st.brain || "?"} · ${st.provider}`;
    }
  });

  // Статус brain: автозапуск при старте, перезапуск из трея, ручной
  // старт/стоп — Rust эмитит agent:brain при каждом изменении, и футер
  // не остаётся «not running» до первой поднявшейся сессии.
  t.event.listen("agent:brain", (e) => {
    renderBrainStatus(e.payload);
    // Brain поднялся — старая ошибка запуска устарела.
    if (e.payload?.running) hideErrorPlate();
  });

  // Сбой запуска brain (автозапуск при старте, перезапуск из трея): Rust
  // шлёт понятный текст (explain_brain_error) — в плашку под полем ввода,
  // а не только в лог.
  t.event.listen("agent:brain_error", (e) => {
    showErrorPlate(e.payload?.message || "Не удалось запустить brain");
  });

  // Подтверждения (pill UI — sprint 2; уже показываем с countdown).
  t.event.listen("agent:confirm", (e) => {
    if (!e.payload) return;
    // Запоминаем окно, которому принадлежит клавиатура (поиск «Пуск»,
    // открытая форма), до любых изменений фокуса: клик по Now уводил его
    // в Freefall, и Enter от brain прилетал в наше окно вместо
    // пользовательского. Команда confirm возвращает фокус обратно перед
    // отправкой confirm.reply { approved: true }.
    tauri?.core?.invoke("remember_foreground_window").catch(() => {});
    showConfirm(e.payload);
  });

  // PTT-состояние (hold/release): кнопка микрофона и индикатор «Listening»
  // следуют за бэкендом — нажатие могло прийти с шортката, а не с кнопки.
  t.event.listen("agent:ptt", (e) => {
    const p = e.payload || {};
    setPttUi(Boolean(p.active), p.level);
  });

  // У brain не настроен STT-провайдер (error.speech_fallback): показать
  // пользователю понятную подсказку вместо голой ошибки (спецификация 3.11.5).
  t.event.listen("agent:speech_fallback", (e) => {
    const p = e.payload || {};
    addStep("error", p.hint || `Голос недоступен: ${p.message || p.code || "audio"}`);
  });

  // Esc×2 / захват управления (sprint 4): выполнение остановлено пользователем,
  // зажатые клавиши отпущены.
  t.event.listen("agent:nack", (e) => {
    const p = e.payload || {};
    const why = p.scope === "escape" ? "Esc×2" : "ввод пользователя";
    const released = (p.released || []).join(", ");
    addStep("error", `Остановлено: ${why}${released ? ` · отпущено: ${released}` : ""}`);
    setLabel("Paused");
  });
}

// ── таймлайн шагов (StepGlyph, Components.swift) ──────────
// done — галочка на canopy-soft; failed — крестик на cutaway@14%;
// active — пульсирующая точка; waiting — кольцо hold; todo — тонкое
// кольцо ink3. Время справа — дельта соседних `at` (часы клиента);
// clock.report (шесть часов) роутером пока не эмитится, это лучшая оценка.
const GLYPH_CHECK =
  '<svg width="9" height="9" viewBox="0 0 12 12" aria-hidden="true"><path d="M2.5 6.2 L4.8 8.5 L9.5 3.5" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/></svg>';
const GLYPH_X =
  '<svg width="8" height="8" viewBox="0 0 12 12" aria-hidden="true"><path d="M3 3 L9 9 M9 3 L3 9" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/></svg>';

function makeGlyph(status) {
  const g = document.createElement("span");
  g.className = "step-glyph " + status;
  // Статичные SVG-метки (не данные модели): innerHTML безопасен.
  if (status === "done") g.innerHTML = GLYPH_CHECK;
  else if (status === "failed") g.innerHTML = GLYPH_X;
  return g;
}

let lastStepAt = null;

function renderPlanned(cmds) {
  const list = $("step-timeline");
  if (!list) return;
  list.innerHTML = "";
  lastStepAt = null;
  for (const c of cmds) {
    const li = document.createElement("li");
    li.className = "todo";
    li.dataset.cmdId = c.cmd_id;
    li.append(makeGlyph("todo"));
    const line = document.createElement("span");
    line.className = "step-line";
    line.textContent = c.line; // textContent: текст модели не HTML
    li.appendChild(line);
    list.appendChild(li);
  }
}

function renderResults(results) {
  const list = $("step-timeline");
  if (!list) return;
  for (const r of results) {
    // Сравнение через dataset, не через селектор: cmd_id приходит из brain.
    const li = Array.from(list.children).find((el) => el.dataset?.cmdId === r.cmd_id);
    if (!li) continue;
    const status = r.ok ? "done" : "failed";
    li.className = status;
    const old = li.querySelector(".step-glyph");
    if (old) old.replaceWith(makeGlyph(status));
    if (!r.ok && r.error) {
      const dur = document.createElement("span");
      dur.className = "step-dur error";
      dur.textContent = r.error;
      li.appendChild(dur);
    } else if (typeof r.at === "number" && lastStepAt !== null) {
      const d = Math.max(0, r.at - lastStepAt);
      // dry-run исполняет шаги мгновенно (дельта ~0) — не засоряем
      // колонку нулями; реальное время показываем, когда оно есть.
      if (d >= 0.05) {
        const dur = document.createElement("span");
        dur.className = "step-dur";
        dur.textContent = d.toFixed(1) + " s";
        li.appendChild(dur);
      }
    }
    if (typeof r.at === "number") lastStepAt = r.at;
  }
}

function addStep(kind, text) {
  const list = $("step-timeline");
  if (!list) return;
  const status = kind === "error" ? "failed" : "done";
  const li = document.createElement("li");
  li.className = status;
  li.append(makeGlyph(status));
  const line = document.createElement("span");
  line.className = "step-line";
  line.textContent = text;
  li.appendChild(line);
  list.appendChild(li);
}

// ── режимы ────────────────────────────────────────────────
const MODE_NOTES = {
  "dry-run": "Показывает, что делалось бы. Ничего не нажимается.",
  background: "Работает внутри целевого приложения. Курсор остаётся на месте.",
  drive: "Использует реальные мышь и клавиатуру. Движение — взять управление.",
};

// Drive consent (спецификация 3.7): при первом выборе режима Drive — явное
// предупреждение. «Разрешить Drive» сохраняет drive_consent (config.toml).
let driveConsent = false;

async function loadDriveConsent() {
  if (!tauri) return;
  try {
    const config = await tauri.core.invoke("get_config");
    driveConsent = Boolean(config && config.drive_consent);
  } catch (err) {
    console.warn("get_config:", err);
  }
}

function applyMode(btn) {
  document.querySelectorAll(".mode-btn").forEach((b) => b.setAttribute("aria-checked", "false"));
  btn.setAttribute("aria-checked", "true");
  const note = $("mode-note");
  if (note) note.textContent = MODE_NOTES[btn.dataset.mode] || "";
  if (tauri) tauri.core.invoke("set_mode", { mode: btn.dataset.mode }).catch(console.warn);
}

function selectMode(btn) {
  if (btn.disabled) return;
  // Drive двигает реальные мышь и клавиатуру: сначала явное согласие.
  if (btn.dataset.mode === "drive" && !driveConsent) {
    showConsent(btn);
    return;
  }
  applyMode(btn);
}

function showConsent(pendingBtn) {
  const overlay = $("consent-overlay");
  if (!overlay) return;
  overlay.dataset.pendingMode = (pendingBtn && pendingBtn.dataset.mode) || "drive";
  overlay.hidden = false;
}

function hideConsent() {
  const overlay = $("consent-overlay");
  if (overlay) overlay.hidden = true;
}

async function allowConsent() {
  const overlay = $("consent-overlay");
  const mode = (overlay && overlay.dataset.pendingMode) || "drive";
  hideConsent();
  if (!tauri) return;
  try {
    await tauri.core.invoke("set_drive_consent", { granted: true });
    driveConsent = true;
    const btn = document.querySelector(`.mode-btn[data-mode="${mode}"]`);
    if (btn) applyMode(btn);
  } catch (err) {
    console.warn("set_drive_consent:", err);
  }
}

function cancelConsent() {
  // Pending-режим не применялся — предыдущий выбор остаётся.
  hideConsent();
}

// ── confirm pill (confirm.request → confirm.reply) ────────
// ConfirmPill (BuddyViews.swift): кольцо отсчёта (дуга hold по трек
// ink@12%) + секунды внутри + сводка + «in N s» + Cancel (залитый) / Now.
// Таймаут = отказ (правило протокола).
let confirmTimer = null;
const RING_RADIUS = 9;
const RING_CIRC = 2 * Math.PI * RING_RADIUS;

function showConfirm(req) {
  const pill = $("confirm-pill");
  if (!pill) return;
  pill.hidden = false;
  pill.dataset.confirmId = req.confirm_id;
  $("confirm-summary").textContent = req.summary || "Подтвердите действие";
  const total = Math.max(1, req.countdown_s ?? 30);
  let left = Math.ceil(total);
  const cd = $("confirm-countdown");
  const inEl = $("confirm-in");
  const ring = $("confirm-ring-progress");
  if (ring) {
    ring.style.strokeDasharray = String(RING_CIRC);
    ring.style.strokeDashoffset = "0";
  }
  const paint = () => {
    const shown = Math.max(left, 0);
    if (cd) cd.textContent = String(shown);
    if (inEl) inEl.textContent = "in " + shown + " s";
    if (ring) ring.style.strokeDashoffset = String(RING_CIRC * (1 - left / total));
  };
  paint();
  clearInterval(confirmTimer);
  confirmTimer = setInterval(() => {
    left -= 1;
    paint();
    if (left <= 0) {
      clearInterval(confirmTimer);
      // Таймаут = отказ: brain сам посчитает отказ по таймауту, но клиент
      // отвечает явно.
      replyConfirm(req.confirm_id, false);
      hideConfirm();
    }
  }, 1000);
}

function hideConfirm() {
  clearInterval(confirmTimer);
  const pill = $("confirm-pill");
  if (pill) pill.hidden = true;
}

function replyConfirm(confirmId, approved) {
  if (!tauri) return;
  tauri.core.invoke("confirm", { confirmId, approved }).catch(console.warn);
}

// ── PTT: удержание = запись (ptt_start), отпускание = отправка (ptt_stop) ──
// Глобальный шорткат talk (Ctrl+Space по умолчанию) управляет теми же
// командами; событие agent:ptt держит этот UI в синхроне с бэкендом —
// индикатор горит и от шортката, и от кнопки. Состоянием владеет бэкенд
// (идемпотентные команды), поэтому фронтенд не хранит свою копию.

function setPttUi(active, level) {
  const mic = $("btn-mic");
  if (mic) {
    mic.classList.toggle("recording", active);
    mic.setAttribute("aria-pressed", String(active));
    if (active) mic.style.setProperty("--mic-level", (level ?? 0).toFixed(2));
  }
  // Спецификация 4.3: «Listening» показывается, только пока микрофон реально
  // пишет; после отпускания brain берётся за транскрипт → «Thinking».
  if (active) setLabel("Listening");
  else if ($("status-label")?.textContent === "Listening") setLabel("Thinking");
}

async function pttStart() {
  if (!tauri) return;
  try {
    await tauri.core.invoke("ptt_start");
  } catch (err) {
    setLabel("Error");
    addStep("error", String(err));
  }
}

async function pttStop() {
  // Без гарда по локальному состоянию: при быстром тапе отпускание должно
  // дойти до бэкенда, даже если индикатор ещё не успел зажечься. Бэкенд
  // идемпотентен и сам разберётся, записывался ли микрофон.
  if (!tauri) return;
  try {
    await tauri.core.invoke("ptt_stop");
  } catch (err) {
    console.warn("ptt_stop:", err);
  }
}

function bindMic() {
  const mic = $("btn-mic");
  if (!mic) return;
  // Мышь и тач: нажатие — старт, отпускание/увод курсора — стоп.
  mic.addEventListener("mousedown", (e) => {
    e.preventDefault();
    pttStart();
  });
  mic.addEventListener("mouseleave", () => pttStop());
  mic.addEventListener("touchstart", (e) => {
    e.preventDefault();
    pttStart();
  }, { passive: false });
  mic.addEventListener("touchend", () => pttStop());
  mic.addEventListener("touchcancel", () => pttStop());
  // Отпускание за пределами кнопки (курсор увели) тоже останавливает запись.
  window.addEventListener("mouseup", () => pttStop());
  // Долгое нажатие не должно открывать контекстное меню (touch).
  mic.addEventListener("contextmenu", (e) => e.preventDefault());
}

// ── overlay window: aiming indicator + click markers ──────
function bindOverlay() {
  const t = window.__TAURI__;
  const canvas = $("overlay-canvas");
  if (!canvas || !t?.core?.invoke || !t?.event?.listen) return;
  const ctx = canvas.getContext("2d");
  let origin = { x: 0, y: 0 };
  /** @type {{x:number,y:number,w:number,h:number,born:number}[]} */
  let markers = [];
  let safety = null; // {x, y} while the gate decides

  // The overlay covers the primary monitor; global physical pixels map into
  // it. The backing store is the physical rect (1 canvas px = 1 screen
  // physical px), the CSS size divides by the device pixel ratio so the
  // canvas fills the viewport at any display scale.
  t.core
    .invoke("overlay_metrics")
    .then((m) => {
      origin = { x: m.x, y: m.y };
      canvas.width = Math.round(m.width);
      canvas.height = Math.round(m.height);
      const dpr = window.devicePixelRatio || 1;
      canvas.style.width = `${m.width / dpr}px`;
      canvas.style.height = `${m.height / dpr}px`;
    })
    .catch((err) => console.warn("overlay_metrics:", err));

  // computer.safety.started/finished: the crosshair flies to the target
  // while the gate decides; a withdrawn line takes it back.
  t.event.listen("agent:safety", (e) => {
    const p = e.payload || {};
    if (p.phase === "started" && !p.withdrawn) {
      const target = p.target || {};
      if (target.x !== undefined && target.y !== undefined) {
        safety = { x: target.x, y: target.y };
      }
    } else {
      safety = null;
    }
  });

  // Command executions: a point marker (coordinate lines) or an element
  // rect, pulsing with auto-clear after ~1.5 s.
  t.event.listen("agent:click", (e) => {
    const p = e.payload;
    if (!p) return;
    markers.push({
      x: p.x,
      y: p.y,
      w: p.w || 0,
      h: p.h || 0,
      born: performance.now(),
    });
  });

  const MARKER_MS = 1500;
  // Canopy (Theme.Palette.canopy = #FF7246) — цвет маркеров, как ripple
  // в macOS OverlayRootView (Circle().stroke(canopy, lineWidth: 2)).
  const CANOPY = "255, 114, 70";
  function frame(now) {
    ctx.clearRect(0, 0, canvas.width, canvas.height);
    if (safety) {
      const x = safety.x - origin.x;
      const y = safety.y - origin.y;
      ctx.strokeStyle = `rgba(${CANOPY}, 0.9)`;
      ctx.lineWidth = 2;
      ctx.beginPath();
      ctx.arc(x, y, 14, 0, Math.PI * 2);
      ctx.moveTo(x - 22, y);
      ctx.lineTo(x - 8, y);
      ctx.moveTo(x + 8, y);
      ctx.lineTo(x + 22, y);
      ctx.moveTo(x, y - 22);
      ctx.lineTo(x, y - 8);
      ctx.moveTo(x, y + 8);
      ctx.lineTo(x, y + 22);
      ctx.stroke();
    }
    markers = markers.filter((m) => now - m.born < MARKER_MS);
    for (const m of markers) {
      const t01 = (now - m.born) / MARKER_MS;
      const alpha = 1 - t01;
      const x = m.x - origin.x;
      const y = m.y - origin.y;
      ctx.strokeStyle = `rgba(${CANOPY}, ${alpha.toFixed(3)})`;
      ctx.lineWidth = 2;
      if (m.w > 0 && m.h > 0) {
        const grow = 6 * t01;
        ctx.strokeRect(x - grow, y - grow, m.w + grow * 2, m.h + grow * 2);
      } else {
        const r = 5 + 16 * t01;
        ctx.beginPath();
        ctx.arc(x, y, r, 0, Math.PI * 2);
        ctx.stroke();
        ctx.fillStyle = `rgba(${CANOPY}, ${(alpha * 0.25).toFixed(3)})`;
        ctx.fill();
      }
    }
    requestAnimationFrame(frame);
  }
  requestAnimationFrame(frame);
}

// ── wire ──────────────────────────────────────────────────
document.addEventListener("DOMContentLoaded", () => {
  if (IS_OVERLAY) {
    bindOverlay();
    return;
  }
  init();
  bindAutoFit();

  $("error-doctor")?.addEventListener("click", openDiagnostics);

  const ask = $("ask-input");
  ask?.addEventListener("keydown", (e) => {
    if (e.key === "Enter") sendTask();
  });

  document.querySelectorAll(".mode-btn").forEach((b) => {
    b.addEventListener("click", () => selectMode(b));
  });

  bindMic();
  $("btn-stop")?.addEventListener("click", () => {
    setLabel("Paused");
    if (tauri) tauri.core.invoke("stop_task").catch(console.warn);
  });
  $("btn-settings")?.addEventListener("click", () => {
    // Окно «Настройки и диагностика» (sprint 4): вкладка «Настройки».
    if (tauri) {
      tauri.core
        .invoke("show_window", { label: "settings", tab: "settings" })
        .catch(console.warn);
    }
  });
  $("btn-minimize")?.addEventListener("click", () => {
    if (tauri) tauri.core.invoke("minimize_window").catch(console.warn);
  });
  $("consent-allow")?.addEventListener("click", allowConsent);
  $("consent-cancel")?.addEventListener("click", cancelConsent);

  $("confirm-cancel")?.addEventListener("click", () => {
    const id = $("confirm-pill")?.dataset?.confirmId;
    replyConfirm(id, false);
    hideConfirm();
  });
  $("confirm-now")?.addEventListener("click", () => {
    const id = $("confirm-pill")?.dataset?.confirmId;
    replyConfirm(id, true);
    hideConfirm();
  });

  bindAgentEvents();
});
