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
const STATE_CLASS = {
  Idle: "",
  Listening: "listening",
  Thinking: "thinking",
  Working: "working",
  Paused: "paused",
  "Waiting for you": "thinking",
  Error: "error",
  Done: "done",
};

function setLabel(label) {
  const dot = $("status-dot");
  const text = $("status-label");
  if (dot) dot.className = "status-dot " + (STATE_CLASS[label] ?? "");
  if (text) text.textContent = label;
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
    // Список целей свежий, когда пользователь готов его выбирать.
    $("target-input")?.addEventListener("focus", loadTargetApps);
  } catch (err) {
    console.warn("init:", err);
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
async function sendTask() {
  const input = $("ask-input");
  const text = input?.value?.trim();
  if (!text || !tauri) return;
  const mode = document.querySelector(".mode-btn[aria-checked='true']")?.dataset.mode || "dry-run";
  const target = $("target-input")?.value?.trim() || null;
  try {
    await tauri.core.invoke("send_task", { text, mode, targetApp: target });
    input.value = "";
    $("task-card").hidden = false;
    $("task-title").textContent = text;
    setLabel("Thinking");
  } catch (err) {
    setLabel("Error");
    addStep("error", String(err));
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
    if (task.state === "done") setLabel("Done");
    if (task.state === "stopped") setLabel("Paused");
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
    addStep("error", `${e.payload?.code || "error"}: ${e.payload?.message || ""}`);
  });

  t.event.listen("agent:state", (e) => {
    const st = e.payload;
    const el = $("brain-state");
    if (el && st?.provider) {
      el.textContent = `brain: ${st.brain || "?"} · ${st.provider}`;
    }
  });

  // Подтверждения (pill UI — sprint 2; уже показываем с countdown).
  t.event.listen("agent:confirm", (e) => {
    if (e.payload) showConfirm(e.payload);
  });
}

// ── таймлайн шагов ────────────────────────────────────────
function renderPlanned(cmds) {
  const list = $("step-timeline");
  if (!list) return;
  list.innerHTML = "";
  for (const c of cmds) {
    const li = document.createElement("li");
    li.dataset.cmdId = c.cmd_id;
    const mark = document.createElement("span");
    mark.className = "step-mark";
    mark.textContent = "•";
    const line = document.createElement("span");
    line.className = "step-line";
    line.textContent = c.line; // textContent: текст модели не HTML
    li.append(mark, line);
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
    li.classList.add(r.ok ? "done" : "failed");
    const mark = li.querySelector(".step-mark");
    if (mark) mark.textContent = r.ok ? "✓" : "✕";
    if (!r.ok && r.error) {
      const dur = document.createElement("span");
      dur.className = "step-dur";
      dur.textContent = r.error;
      li.appendChild(dur);
    }
  }
}

function addStep(kind, text) {
  const list = $("step-timeline");
  if (!list) return;
  const li = document.createElement("li");
  li.className = kind === "error" ? "failed" : "done";
  const mark = document.createElement("span");
  mark.className = "step-mark";
  mark.textContent = kind === "error" ? "✕" : "💬";
  const line = document.createElement("span");
  line.className = "step-line";
  line.textContent = text;
  li.append(mark, line);
  list.appendChild(li);
}

// ── режимы ────────────────────────────────────────────────
const MODE_NOTES = {
  "dry-run": "Показывает, что делалось бы. Ничего не нажимается.",
  background: "Работает внутри целевого приложения. Курсор остаётся на месте.",
  drive: "Использует реальные мышь и клавиатуру. Движение — взять управление.",
};

function selectMode(btn) {
  if (btn.disabled) return;
  document.querySelectorAll(".mode-btn").forEach((b) => b.setAttribute("aria-checked", "false"));
  btn.setAttribute("aria-checked", "true");
  const note = $("mode-note");
  if (note) note.textContent = MODE_NOTES[btn.dataset.mode] || "";
  if (tauri) tauri.core.invoke("set_mode", { mode: btn.dataset.mode }).catch(console.warn);
}

// ── confirm pill (confirm.request → confirm.reply) ────────
let confirmTimer = null;

function showConfirm(req) {
  const pill = $("confirm-pill");
  if (!pill) return;
  pill.hidden = false;
  pill.dataset.confirmId = req.confirm_id;
  $("confirm-summary").textContent = req.summary || "Подтвердите действие";
  let left = Math.ceil(req.countdown_s ?? 30);
  const cd = $("confirm-countdown");
  cd.textContent = left + "s";
  clearInterval(confirmTimer);
  confirmTimer = setInterval(() => {
    left -= 1;
    cd.textContent = Math.max(left, 0) + "s";
    if (left <= 0) {
      clearInterval(confirmTimer);
      // Таймаут = отказ (правило протокола): brain сам посчитает отказ по таймауту,
      // но клиент также отвечает явно.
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

// ── PTT (заглушка UI; запись аудио — sprint-3) ────────────
function toggleMic() {
  const mic = $("btn-mic");
  if (!mic) return;
  mic.classList.toggle("recording");
  setLabel(mic.classList.contains("recording") ? "Listening" : "Idle");
  // TODO(sprint-3): hold/release global shortcut → kind=2 PCM16 24kHz кадры
  //   → input.audio.end; on-device STT fallback при error.speech_fallback.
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
  function frame(now) {
    ctx.clearRect(0, 0, canvas.width, canvas.height);
    if (safety) {
      const x = safety.x - origin.x;
      const y = safety.y - origin.y;
      ctx.strokeStyle = "rgba(249, 115, 22, 0.9)";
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
      ctx.strokeStyle = `rgba(249, 115, 22, ${alpha.toFixed(3)})`;
      ctx.lineWidth = 2.5;
      if (m.w > 0 && m.h > 0) {
        const grow = 6 * t01;
        ctx.strokeRect(x - grow, y - grow, m.w + grow * 2, m.h + grow * 2);
      } else {
        const r = 6 + 18 * t01;
        ctx.beginPath();
        ctx.arc(x, y, r, 0, Math.PI * 2);
        ctx.stroke();
        ctx.fillStyle = `rgba(249, 115, 22, ${(alpha * 0.35).toFixed(3)})`;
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

  const ask = $("ask-input");
  ask?.addEventListener("keydown", (e) => {
    if (e.key === "Enter") sendTask();
  });

  document.querySelectorAll(".mode-btn").forEach((b) => {
    b.addEventListener("click", () => selectMode(b));
  });

  $("btn-mic")?.addEventListener("click", toggleMic);
  $("btn-stop")?.addEventListener("click", () => {
    setLabel("Paused");
    if (tauri) tauri.core.invoke("stop_task").catch(console.warn);
  });
  $("btn-settings")?.addEventListener("click", () => {
    // TODO(sprint-4): окно настроек (провайдеры/модели/голос/шорткаты/privacy)
  });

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
