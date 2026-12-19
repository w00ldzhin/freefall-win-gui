// freefall-win-gui — окно «Настройки и диагностика» (sprint 4).
// Вкладки: Настройки / Первый запуск (онбординг) / История / Диагностика.
// Мост — window.__TAURI__ (withGlobalTauri: true), команды src-tauri/src/commands.rs.
// Референсы: SettingsView.swift, OnboardingView.swift, HistoryView.swift,
// cli.py::cmd_doctor (upstream-freefall).

"use strict";

const tauri = window.__TAURI__ || null;

const $ = (id) => document.getElementById(id);

// Провайдеры, которым нужен API-ключ (ollama — локальный сервер, fake — демо).
const KEY_PROVIDERS = new Set(["openai", "gemini", "deepseek", "openrouter"]);

// Провайдеры, у которых ключ опционален (custom — локальный сервер работает и без ключа).
const OPTIONAL_KEY_PROVIDERS = new Set(["custom"]);

// Показывать ли блок API-ключа (нужен или опционален).
function showKeyBlock(provider) {
  return KEY_PROVIDERS.has(provider) || OPTIONAL_KEY_PROVIDERS.has(provider);
}

// Провайдер с настраиваемым base_url (OpenAI-compatible).
function isCustomProvider(provider) {
  return provider === "custom";
}

// Подсказки модели по умолчанию для каждого провайдера.
const MODEL_PLACEHOLDERS = {
  openai: "например gpt-5.2",
  gemini: "например gemini-2.5-pro",
  deepseek: "например deepseek-chat",
  openrouter: "например openai/gpt-5.2",
  ollama: "имя модели ollama, например llama3.2",
  fake: "demo",
  custom: "имя модели сервера, например llama-3.2",
};

let config = null; // текущий config (get_config)
let firstRun = false;

// ── вкладки ────────────────────────────────────────────────
function selectTab(name) {
  document.querySelectorAll(".tab-btn").forEach((btn) => {
    const selected = btn.dataset.tab === name;
    btn.setAttribute("aria-selected", String(selected));
  });
  document.querySelectorAll(".tab-panel").forEach((panel) => {
    panel.hidden = panel.id !== `tab-${name}`;
  });
  if (name === "history") loadHistory();
  if (name === "onboarding") startWizard();
}

function bindTabs() {
  document.querySelectorAll(".tab-btn").forEach((btn) => {
    btn.addEventListener("click", () => selectTab(btn.dataset.tab));
  });
  // Трей/шестерёнка могут попросить конкретную вкладку (show_window tab).
  tauri?.event?.listen("settings:tab", (e) => {
    const tab = e.payload?.tab;
    if (tab && document.querySelector(`.tab-btn[data-tab="${tab}"]:not([hidden])`)) {
      selectTab(tab);
    } else if (tab === "onboarding" && firstRun) {
      selectTab("onboarding");
    }
  });
}

// ── вкладка «Настройки» ────────────────────────────────────
function applyKeyVisibility() {
  const provider = $("set-provider")?.value || "fake";
  const block = $("key-block");
  if (block) block.style.display = showKeyBlock(provider) ? "" : "none";
  // Base URL — только для custom (OpenAI-compatible сервер).
  const urlBlock = $("base-url-block");
  if (urlBlock) urlBlock.hidden = !isCustomProvider(provider);
  const model = $("set-model");
  if (model) model.placeholder = MODEL_PLACEHOLDERS[provider] || "";
}

async function refreshKeyState() {
  const provider = $("set-provider")?.value || "fake";
  const el = $("key-state");
  if (!el) return;
  if (!tauri || !showKeyBlock(provider)) {
    el.textContent = "";
    return;
  }
  try {
    const state = await tauri.core.invoke("api_key_state", { provider });
    if (state === "saved") el.textContent = "Ключ сохранён локально.";
    else if (state === "missing") el.textContent = "Ключ не задан — провайдер не заработает.";
    else if (state === "not-needed")
      el.textContent = isCustomProvider(provider)
        ? "Ключ не задан — необязательно для локального сервера."
        : "Ключ не нужен.";
    else el.textContent = state;
  } catch (err) {
    console.warn("api_key_state:", err);
  }
}

async function loadSettings() {
  if (!tauri) return;
  try {
    config = await tauri.core.invoke("get_config");
  } catch (err) {
    console.warn("get_config:", err);
    return;
  }
  if (!config) return;
  const provider = config.provider?.name || "fake";
  $("set-provider").value = provider;
  $("set-model").value = config.provider?.model || "";
  $("set-disable-thinking").checked = config.provider?.disable_thinking ?? true;
  $("set-base-url").value = config.provider?.base_url || "";
  $("set-python").value = config.brain?.python || "";
  $("set-auto-start").checked = Boolean(config.brain?.auto_start);
  $("set-cmd-shortcut").value = config.shortcuts?.command_box || "";
  $("set-talk-shortcut").value = config.shortcuts?.talk || "";
  $("set-timeout").value = config.timeouts?.brain_start_secs ?? 60;
  $("set-request-timeout").value = config.timeouts?.request_timeout_s ?? 300;
  $("set-confirmations").checked = config.safety?.confirmations ?? true;
  const consent = $("consent-state");
  if (consent) {
    consent.textContent = config.drive_consent
      ? "дано (Drive разблокирован)"
      : "не дано (Drive заблокирован)";
  }
  applyKeyVisibility();
  refreshKeyState();
}

function keyProvider() {
  return $("set-provider")?.value || "fake";
}

async function saveKey() {
  if (!tauri) return;
  const key = $("set-api-key").value.trim();
  if (!key) return;
  try {
    await tauri.core.invoke("set_api_key", { provider: keyProvider(), key });
    $("set-api-key").value = "";
    refreshKeyState();
    setStatus("Ключ сохранён.");
  } catch (err) {
    setStatus(`Не удалось сохранить ключ: ${err}`);
  }
}

async function clearKey() {
  if (!tauri) return;
  try {
    await tauri.core.invoke("clear_api_key", { provider: keyProvider() });
    refreshKeyState();
    setStatus("Ключ удалён.");
  } catch (err) {
    setStatus(`Не удалось удалить ключ: ${err}`);
  }
}

async function findPython() {
  if (!tauri) return;
  try {
    const found = await tauri.core.invoke("find_brain_python");
    if (found) {
      $("set-python").value = found;
      setStatus("Python найден.");
    } else {
      setStatus(
        "Не найдено: укажите путь вручную (MSI: brain\\python\\python.exe) или установите freefall-brain."
      );
    }
  } catch (err) {
    setStatus(`Поиск не удался: ${err}`);
  }
}

async function resetConsent() {
  if (!tauri) return;
  try {
    await tauri.core.invoke("set_drive_consent", { granted: false });
    $("consent-state").textContent = "не дано (Drive заблокирован)";
    setStatus("Согласие Drive сброшено.");
  } catch (err) {
    setStatus(`Не удалось сбросить: ${err}`);
  }
}

function setStatus(text) {
  const el = $("settings-status");
  if (el) el.textContent = text;
}

async function saveSettings() {
  if (!tauri) return;
  const patch = {
    provider: {
      name: $("set-provider").value,
      model: $("set-model").value.trim(),
      base_url: $("set-base-url")?.value.trim() || "",
      disable_thinking: $("set-disable-thinking").checked,
    },
    brain: {
      python: $("set-python").value.trim() || null,
      auto_start: $("set-auto-start").checked,
    },
    shortcuts: {
      command_box: $("set-cmd-shortcut").value.trim(),
      talk: $("set-talk-shortcut").value.trim(),
    },
    timeouts: {
      brain_start_secs: Number($("set-timeout").value) || 60,
      // 0 = без жёсткого таймаута (провайдеры выставляют timeout=None).
      request_timeout_s: Number($("set-request-timeout").value) || 0,
    },
    safety: {
      confirmations: $("set-confirmations").checked,
    },
  };
  try {
    await tauri.core.invoke("save_config", { patch });
    setStatus("Сохранено.");
    // Первый запуск завершён: вкладка онбординга больше не нужна.
    firstRun = false;
    const obBtn = document.querySelector('.tab-btn[data-tab="onboarding"]');
    if (obBtn) obBtn.hidden = true;
  } catch (err) {
    setStatus(`Не удалось сохранить: ${err}`);
  }
}

function bindSettingsTab() {
  $("set-provider")?.addEventListener("change", () => {
    applyKeyVisibility();
    refreshKeyState();
  });
  $("toggle-key")?.addEventListener("click", () => {
    const input = $("set-api-key");
    if (!input) return;
    input.type = input.type === "password" ? "text" : "password";
  });
  $("save-key")?.addEventListener("click", saveKey);
  $("clear-key")?.addEventListener("click", clearKey);
  $("find-python")?.addEventListener("click", findPython);
  $("reset-consent")?.addEventListener("click", resetConsent);
  $("save-settings")?.addEventListener("click", saveSettings);
  // Пресеты base_url: клик подставляет URL в поле и сразу грузет модели сервера.
  document.querySelectorAll(".preset-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      const input = $("set-base-url");
      if (input) input.value = btn.dataset.url || "";
      fetchRemoteModels(settingsModelsArgs());
    });
  });
  // Кнопка «Загрузить модели» и автозагрузка при потере фокуса с Base URL.
  $("load-models")?.addEventListener("click", () => fetchRemoteModels(settingsModelsArgs()));
  $("set-base-url")?.addEventListener("blur", () => {
    const url = $("set-base-url")?.value.trim() || "";
    if (url && url !== loadedModelsUrl.settings) {
      fetchRemoteModels(settingsModelsArgs());
    }
  });
  // Выбор из загруженного списка подставляется в поле «Модель» (ручной ввод
  // остаётся доступен: нестандартный сервер может не отдать /models).
  $("set-remote-models")?.addEventListener("change", () => {
    const select = $("set-remote-models");
    const model = $("set-model");
    if (select && model && select.value) model.value = select.value;
  });
}

// ── модели с OpenAI-совместимого сервера (GET /models) ────────

// Base URL, для которого список уже загружен: blur не перезапрашивает
// один и тот же адрес, но перезагрузит изменённый.
const loadedModelsUrl = { settings: "", onboarding: "" };

function settingsModelsArgs() {
  return {
    scope: "settings",
    urlInput: "set-base-url",
    select: "set-remote-models",
    status: "models-status",
    keyInput: "set-api-key",
    button: "load-models",
  };
}

function wizardModelsArgs() {
  return {
    scope: "onboarding",
    urlInput: "ob-base-url",
    select: "ob-remote-models",
    status: "ob-models-status",
    keyInput: "ob-api-key",
    button: "ob-load-models",
  };
}

// Список моделей с сервера (команда fetch_remote_models): Vision-модели
// доступны для выбора, текстовые — disabled. Ошибка сервера не блокирует
// ручной ввод имени модели.
async function fetchRemoteModels({ scope, urlInput, select, status, keyInput, button }) {
  if (!tauri) return;
  const baseUrl = $(urlInput)?.value.trim() || "";
  const statusEl = $(status);
  const buttonEl = $(button);
  const showStatus = (text) => {
    if (statusEl) {
      statusEl.hidden = false;
      statusEl.textContent = text;
    }
  };
  if (!baseUrl) {
    showStatus("Сначала укажите Base URL сервера.");
    return;
  }
  if (!/^https?:\/\//i.test(baseUrl)) {
    showStatus("Base URL должен начинаться с http:// или https://.");
    return;
  }
  // Ключ опционален: введённый — уходит на сервер, иначе бэкенд возьмёт
  // сохранённый (KeyStore «custom»).
  const apiKey = $(keyInput)?.value.trim() || null;
  if (buttonEl) buttonEl.disabled = true;
  showStatus("Загружаю список моделей…");
  try {
    const models = (await tauri.core.invoke("fetch_remote_models", { baseUrl, apiKey })) || [];
    const visionCount = renderRemoteModels($(select), models);
    loadedModelsUrl[scope] = baseUrl;
    showStatus(
      visionCount > 0
        ? `Загружено ${models.length} моделей, с Vision: ${visionCount}. Выберите в списке или введите имя вручную.`
        : `Загружено ${models.length} моделей, но Vision-модели не найдены — введите имя модели вручную.`
    );
  } catch (err) {
    showStatus(`Не удалось загрузить модели: ${err}. Имя модели можно ввести вручную.`);
  } finally {
    if (buttonEl) buttonEl.disabled = false;
  }
}

// Заполняет select: Vision-модели помечены бейджем [Vision] и доступны,
// текстовые (supportsVision === false) — disabled с пометкой, чтобы их
// случайно не выбрали для задач со скриншотами.
function renderRemoteModels(select, models) {
  if (!select) return 0;
  select.innerHTML = "";
  const placeholder = document.createElement("option");
  placeholder.value = "";
  placeholder.textContent = "— выберите модель —";
  select.appendChild(placeholder);
  let visionCount = 0;
  for (const model of models) {
    const option = document.createElement("option");
    option.value = model.id;
    if (model.supportsVision) {
      option.textContent = `[Vision] ${model.id}`;
      visionCount += 1;
    } else {
      option.textContent = `${model.id} (нет Vision — не видит экран)`;
      option.disabled = true;
    }
    select.appendChild(option);
  }
  select.hidden = false;
  return visionCount;
}

// ── онбординг (спека 4.4: три шага) ────────────────────────
let wizardStep = 1;

function showWizardStep(step) {
  wizardStep = step;
  for (let i = 1; i <= 3; i += 1) {
    $(`wizard-step-${i}`).hidden = i !== step;
  }
  document.querySelectorAll("#wizard-steps li").forEach((li) => {
    const n = Number(li.dataset.step);
    li.classList.toggle("active", n === step);
    li.classList.toggle("done", n < step);
  });
}

function startWizard() {
  // Шаг 1 подставляется текущим конфигом (прерванный онбординг
  // resume'ится — OnboardingFlow.resume).
  if (config) {
    $("ob-provider").value = config.provider?.name || "fake";
    $("ob-model").value = config.provider?.model || "";
    $("ob-disable-thinking").checked = config.provider?.disable_thinking ?? true;
    $("ob-base-url").value = config.provider?.base_url || "";
    const chip = $("ob-shortcut-chip");
    if (chip) chip.textContent = config.shortcuts?.command_box || "Ctrl+Shift+Space";
  }
  applyWizardProviderVisibility();
  showWizardStep(wizardStep === 3 ? 1 : wizardStep);
}

// Видимость полей онбординга под выбранного провайдера: placeholder модели,
// блок ключа (нужен/опционален) и блок base_url (только custom).
function applyWizardProviderVisibility() {
  const provider = $("ob-provider")?.value || "fake";
  const model = $("ob-model");
  if (model) model.placeholder = MODEL_PLACEHOLDERS[provider] || "";
  const keyBlock = $("ob-key-block");
  if (keyBlock) keyBlock.style.display = showKeyBlock(provider) ? "" : "none";
  const urlBlock = $("ob-base-url-block");
  if (urlBlock) urlBlock.hidden = !isCustomProvider(provider);
  // Загрузка моделей — только для custom (OpenAI-compatible).
  const modelsBlock = $("ob-models-block");
  if (modelsBlock) modelsBlock.hidden = !isCustomProvider(provider);
}

async function wizardNext1() {
  if (!tauri) return;
  const provider = $("ob-provider").value;
  const model = $("ob-model").value.trim();
  const base_url = $("ob-base-url")?.value.trim() || "";
  const key = $("ob-api-key").value.trim();
  try {
    // Ключ (нужный или опциональный custom) — если введён.
    if (showKeyBlock(provider) && key) {
      await tauri.core.invoke("set_api_key", { provider, key });
    }
    await tauri.core.invoke("save_config", {
      patch: {
        provider: {
          name: provider,
          model,
          base_url,
          disable_thinking: $("ob-disable-thinking").checked,
        },
      },
    });
    config = await tauri.core.invoke("get_config");
    firstRun = false;
    const obBtn = document.querySelector('.tab-btn[data-tab="onboarding"]');
    if (obBtn) obBtn.hidden = true;
    showWizardStep(2);
    runDoctorChecks("ob-doctor-list", ["microphone", "capture", "provider"]);
  } catch (err) {
    console.warn("wizard step 1:", err);
  }
}

function openCommandBox() {
  if (!tauri) return;
  tauri.core.invoke("show_window", { label: "main" }).catch(console.warn);
}

function bindWizard() {
  $("ob-next-1")?.addEventListener("click", wizardNext1);
  $("ob-rerun")?.addEventListener("click", () =>
    runDoctorChecks("ob-doctor-list", ["microphone", "capture", "provider"])
  );
  $("ob-next-2")?.addEventListener("click", () => showWizardStep(3));
  $("ob-open-box")?.addEventListener("click", openCommandBox);
  $("ob-finish")?.addEventListener("click", () => {
    // Окно настроек прячется (а не закрывается) — повторное открытие мгновенно.
    tauri?.core?.invoke("hide_window", { label: "settings" }).catch(console.warn);
  });
  $("ob-provider")?.addEventListener("change", applyWizardProviderVisibility);
  // Модели сервера: кнопка, автозагрузка при потере фокуса с Base URL,
  // выбор из списка подставляется в поле «Модель».
  $("ob-load-models")?.addEventListener("click", () => fetchRemoteModels(wizardModelsArgs()));
  $("ob-base-url")?.addEventListener("blur", () => {
    const url = $("ob-base-url")?.value.trim() || "";
    if (url && url !== loadedModelsUrl.onboarding) {
      fetchRemoteModels(wizardModelsArgs());
    }
  });
  $("ob-remote-models")?.addEventListener("change", () => {
    const select = $("ob-remote-models");
    const model = $("ob-model");
    if (select && model && select.value) model.value = select.value;
  });
}

// ── история (спека 4.6) ────────────────────────────────────
const STATUS_LABELS = {
  done: "выполнено",
  stopped: "остановлено",
  error: "ошибка",
  running: "выполняется",
};

function formatWhen(ts) {
  try {
    const d = new Date(ts * 1000);
    return d.toLocaleString("ru-RU", {
      day: "2-digit",
      month: "2-digit",
      hour: "2-digit",
      minute: "2-digit",
    });
  } catch {
    return String(ts);
  }
}

async function loadHistory() {
  const list = $("history-list");
  const empty = $("history-empty");
  if (!list || !tauri) return;
  let entries = [];
  try {
    entries = await tauri.core.invoke("history_list");
  } catch (err) {
    console.warn("history_list:", err);
    return;
  }
  list.innerHTML = "";
  if (empty) empty.hidden = entries.length > 0;
  for (const entry of entries) {
    const li = document.createElement("li");
    li.className = "history-item";

    const text = document.createElement("span");
    text.className = "history-text";
    text.textContent = entry.text; // textContent: текст задачи не HTML
    text.title = entry.text;

    const meta = document.createElement("span");
    meta.className = "history-meta";
    const target = entry.target_app ? ` · ${entry.target_app}` : "";
    meta.textContent = `${formatWhen(entry.ts)} · ${entry.mode}${target} · шагов: ${entry.steps}`;

    const status = document.createElement("span");
    status.className = `history-status ${entry.status}`;
    status.textContent = STATUS_LABELS[entry.status] || entry.status;

    const replay = document.createElement("button");
    replay.className = "btn";
    replay.textContent = "Повторить";
    replay.addEventListener("click", () => replayTask(entry));

    li.append(text, meta, status, replay);
    list.appendChild(li);
  }
}

async function replayTask(entry) {
  if (!tauri) return;
  try {
    await tauri.core.invoke("send_task", {
      text: entry.text,
      mode: entry.mode,
      targetApp: entry.target_app || null,
      replay: true,
    });
    openCommandBox();
  } catch (err) {
    setStatus(`Повтор не удался: ${err}`);
    selectTab("settings");
  }
}

async function clearHistory() {
  if (!tauri) return;
  try {
    await tauri.core.invoke("history_clear");
    loadHistory();
  } catch (err) {
    console.warn("history_clear:", err);
  }
}

function bindHistory() {
  $("clear-history")?.addEventListener("click", clearHistory);
}

// ── диагностика (спека 4.7) ────────────────────────────────
function renderDoctorChecks(listEl, report, only) {
  if (!listEl) return;
  listEl.innerHTML = "";
  const checks = (report?.checks || []).filter(
    (c) => !only || only.includes(c.id)
  );
  for (const check of checks) {
    const li = document.createElement("li");
    li.className = `doctor-item ${check.status}`;

    const dot = document.createElement("span");
    dot.className = "doctor-dot";

    const body = document.createElement("div");
    body.className = "doctor-body";

    const title = document.createElement("div");
    title.className = "doctor-title";
    title.textContent = check.title;

    const detail = document.createElement("div");
    detail.className = "doctor-detail";
    detail.textContent = check.detail;

    body.append(title, detail);
    if (check.fix) {
      const fix = document.createElement("div");
      fix.className = "doctor-fix";
      fix.textContent = `Совет: ${check.fix}`;
      body.appendChild(fix);
    }
    li.append(dot, body);
    listEl.appendChild(li);
  }
}

async function runDoctorChecks(listId, only) {
  const list = $(listId);
  if (!tauri || !list) return;
  list.innerHTML = "";
  const loading = document.createElement("li");
  loading.className = "hint";
  loading.textContent = "Проверка…";
  list.appendChild(loading);
  try {
    const report = await tauri.core.invoke("run_doctor");
    renderDoctorChecks(list, report, only);
  } catch (err) {
    list.innerHTML = "";
    const error = document.createElement("li");
    error.className = "hint";
    error.textContent = `Проверка не удалась: ${err}`;
    list.appendChild(error);
  }
}

function bindDoctor() {
  $("run-doctor")?.addEventListener("click", () => runDoctorChecks("doctor-list"));
}

// ── инициализация ──────────────────────────────────────────
async function init() {
  bindTabs();
  bindSettingsTab();
  bindWizard();
  bindHistory();
  bindDoctor();
  if (!tauri) return;
  try {
    firstRun = await tauri.core.invoke("first_run");
  } catch (err) {
    console.warn("first_run:", err);
  }
  await loadSettings();
  if (firstRun) {
    // Первый запуск: сразу онбординг (вкладка видима только при first_run).
    const obBtn = document.querySelector('.tab-btn[data-tab="onboarding"]');
    if (obBtn) obBtn.hidden = false;
    if (!$("tab-onboarding").hidden) return;
    selectTab("onboarding");
  }
}

document.addEventListener("DOMContentLoaded", init);