/* Manifest V3 service worker: dynamic auth/framing rules, action click behavior,
   side panel & floating-window orchestration. */
importScripts('common.js');
/* global chrome, EntropyCommon */
const C = EntropyCommon;

const PRIVILEGED = /^(chrome|edge|about|devtools|chrome-extension|moz-extension|view-source|file):/i;
const CHROME_STORE = /^https?:\/\/(chrome\.google\.com\/webstore|chromewebstore\.google\.com)/i;

// Serialize rule updates so saveAndApply / testConnection / storage.onChanged never race.
let rulesQueue = Promise.resolve();
let menuQueue = Promise.resolve();

function applyRules() {
  rulesQueue = rulesQueue.then(async () => {
    try {
      const settings = await C.getSettings();
      const existing = await chrome.declarativeNetRequest.getDynamicRules();
      await chrome.declarativeNetRequest.updateDynamicRules({
        removeRuleIds: existing.map((r) => r.id).filter((id) => C.RULE_IDS.includes(id)),
        addRules: C.buildRules(settings),
      });
    } catch (e) {
      console.warn('[entropy] applyRules failed:', e);
    }
  });
  return rulesQueue;
}

async function applyClickBehavior() {
  const settings = await C.getSettings();
  const behavior = settings.clickBehavior || 'popup';
  try {
    await chrome.action.setPopup({ popup: behavior === 'popup' ? 'popup.html' : '' });
  } catch (e) {
    console.warn('[entropy] setPopup failed:', e);
  }
  try {
    await chrome.sidePanel.setPanelBehavior({ openPanelOnActionClick: behavior === 'sidepanel' });
  } catch (e) {
    console.warn('[entropy] setPanelBehavior failed:', e);
  }
}

function createMenus() {
  menuQueue = menuQueue.then(() => new Promise((resolve) => {
    chrome.contextMenus.removeAll(() => {
      void chrome.runtime.lastError;
      const items = [
        { id: 'entropy-side-panel', title: '在侧边栏打开 Entropy 控制台', contexts: ['all'] },
        { id: 'entropy-floating', title: '在当前页面显示 Entropy 浮窗', contexts: ['all'] },
        { id: 'entropy-options', title: 'Entropy 控制台设置', contexts: ['all'] },
      ];
      let pending = items.length;
      items.forEach((item) => {
        chrome.contextMenus.create(item, () => {
          void chrome.runtime.lastError;
          if (--pending === 0) resolve();
        });
      });
    });
  }));
  return menuQueue;
}

function isUnsupportedPage(url) {
  return !url || PRIVILEGED.test(url) || CHROME_STORE.test(url);
}

async function activeTabId() {
  const tabs = await chrome.tabs.query({ active: true, currentWindow: true });
  return tabs.length ? tabs[0].id : undefined;
}

async function openFloating(tabId) {
  if (tabId == null) tabId = await activeTabId();
  if (tabId == null) return { ok: false, error: '没有活动的标签页' };
  try {
    const tab = await chrome.tabs.get(tabId);
    if (isUnsupportedPage(tab.url)) {
      return { ok: false, error: '当前页面不支持注入浮窗，请改用侧边栏或弹窗' };
    }
    await chrome.scripting.executeScript({
      target: { tabId },
      files: ['common.js', 'floating.js'],
    });
    return { ok: true };
  } catch (e) {
    console.warn('[entropy] openFloating failed:', e);
    return { ok: false, error: String(e && e.message ? e.message : e) };
  }
}

async function openSidePanel(tabId) {
  if (tabId == null) tabId = await activeTabId();
  if (tabId == null) return { ok: false, error: '没有活动的标签页' };
  try {
    await chrome.sidePanel.open({ tabId });
    return { ok: true };
  } catch (e) {
    console.warn('[entropy] sidePanel.open failed:', e);
    return { ok: false, error: String(e && e.message ? e.message : e) };
  }
}

async function fetchWithTimeout(url, timeoutMs) {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), timeoutMs);
  try {
    return await fetch(url, { cache: 'no-store', signal: ctrl.signal });
  } finally {
    clearTimeout(timer);
  }
}

async function testConnection() {
  // Always wait for dynamic DNR auth rules to finish applying before probing.
  await applyRules();
  const settings = await C.getSettings();
  const base = C.normalizeBase(settings.baseUrl);
  // nginx-proxied console uses /ledger/health; a direct backend uses /health.
  const candidates = [base + '/ledger/health', base + '/health'];
  let last = { ok: false, status: 0, error: '无响应' };
  for (const url of candidates) {
    try {
      const res = await fetchWithTimeout(url, 8000);
      if (res.ok || res.status === 401 || res.status === 403) {
        let body = null;
        try { body = await res.json(); } catch (e) { /* not JSON */ }
        return { ok: res.ok, status: res.status, body: body, url: url };
      }
      last = { ok: false, status: res.status, error: 'HTTP ' + res.status };
    } catch (e) {
      const msg = e && e.name === 'AbortError'
        ? '连接超时（8s）'
        : String(e && e.message ? e.message : e);
      last = { ok: false, status: 0, error: msg };
    }
  }
  return last;
}

chrome.runtime.onInstalled.addListener(() => {
  applyRules();
  applyClickBehavior();
  createMenus();
});

chrome.runtime.onStartup.addListener(() => {
  applyRules();
  applyClickBehavior();
});

chrome.storage.onChanged.addListener((changes, area) => {
  if (area !== 'local') return;
  if (changes.baseUrl || changes.user || changes.pass || changes.autoAuth || changes.allowFraming) {
    applyRules();
  }
  if (changes.clickBehavior) applyClickBehavior();
});

chrome.action.onClicked.addListener((tab) => {
  // Fires only when action.setPopup('') was applied (floating behavior).
  // On privileged pages where content script injection is impossible, fall back
  // synchronously inside the user gesture to opening the side panel.
  if (tab && isUnsupportedPage(tab.url)) {
    chrome.sidePanel.open({ tabId: tab.id }).catch((e) => {
      console.warn('[entropy] fallback sidePanel.open failed:', e);
    });
    return;
  }
  C.getSettings().then((settings) => {
    if (settings.clickBehavior === 'floating' && tab && tab.id != null) {
      openFloating(tab.id);
    }
  });
});

chrome.commands.onCommand.addListener((command, tab) => {
  const tabId = tab && tab.id != null ? tab.id : undefined;
  if (command === 'open-side-panel') {
    openSidePanel(tabId);
  } else if (command === 'toggle-floating') {
    if (tab && isUnsupportedPage(tab.url)) {
      openSidePanel(tab.id);
    } else {
      openFloating(tabId);
    }
  }
});

chrome.contextMenus.onClicked.addListener((info, tab) => {
  const tabId = tab && tab.id != null ? tab.id : undefined;
  if (info.menuItemId === 'entropy-side-panel') {
    openSidePanel(tabId);
  } else if (info.menuItemId === 'entropy-floating') {
    if (tab && isUnsupportedPage(tab.url)) {
      openSidePanel(tab.id);
    } else {
      openFloating(tabId);
    }
  } else if (info.menuItemId === 'entropy-options') {
    chrome.runtime.openOptionsPage();
  }
});

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (!msg || !msg.type) return false;
  switch (msg.type) {
    case 'saveAndApply':
      (async () => {
        try {
          if (msg.settings && typeof msg.settings === 'object') {
            await C.saveSettings(msg.settings);
          }
          await applyRules();
          await applyClickBehavior();
          sendResponse({ ok: true });
        } catch (e) {
          sendResponse({ ok: false, error: String(e && e.message ? e.message : e) });
        }
      })();
      return true;
    case 'ensureRules':
      applyRules().then(() => sendResponse({ ok: true }));
      return true;
    case 'openFloating':
      openFloating(msg.tabId).then(sendResponse);
      return true;
    case 'closeFloating':
      (async () => {
        const tabId = msg.tabId == null ? await activeTabId() : msg.tabId;
        if (tabId == null) { sendResponse({ ok: false }); return; }
        try {
          await chrome.tabs.sendMessage(tabId, { type: 'entropy-close-float' });
          sendResponse({ ok: true });
        } catch (e) { sendResponse({ ok: false, error: String(e) }); }
      })();
      return true;
    case 'openSidePanel':
      openSidePanel(msg.tabId).then(sendResponse);
      return true;
    case 'testConnection':
      testConnection().then(sendResponse);
      return true;
    case 'openOptions':
      chrome.runtime.openOptionsPage();
      sendResponse({ ok: true });
      return false;
    case 'openTab':
      if (msg.url && /^https?:\/\//i.test(msg.url)) {
        chrome.tabs.create({ url: msg.url });
        sendResponse({ ok: true });
      } else {
        sendResponse({ ok: false, error: 'invalid url' });
      }
      return false;
    default:
      return false;
  }
});
