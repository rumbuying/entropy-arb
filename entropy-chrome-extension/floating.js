/* Content script: a draggable / resizable floating window on the current page.
   Injected on demand by background.js via chrome.scripting.executeScript
   together with common.js. */
(function () {
  'use strict';
  /* global chrome, EntropyCommon */
  const C = EntropyCommon;
  const HOST_ID = 'entropy-console-floating-host';
  const DEFAULT_RECT = { left: 24, top: 24, width: 430, height: 560 };

  // Re-injection toggles visibility (also used by the Alt+Shift+F shortcut).
  const existing = document.getElementById(HOST_ID);
  if (existing) {
    const wasVisible = existing.dataset.visible !== '0';
    existing.dataset.visible = wasVisible ? '0' : '1';
    existing.style.display = wasVisible ? 'none' : 'block';
    return;
  }

  const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));

  const host = document.createElement('div');
  host.id = HOST_ID;
  host.dataset.visible = '1';
  host.dataset.minimized = '0';
  host.dataset.prevHeight = DEFAULT_RECT.height + 'px';
  host.style.cssText = 'position:fixed;z-index:2147483647;display:block;left:24px;top:24px;' +
    'width:' + DEFAULT_RECT.width + 'px;height:' + DEFAULT_RECT.height + 'px;margin:0;padding:0;';
  (document.body || document.documentElement).appendChild(host);

  const shadow = host.attachShadow({ mode: 'open' });
  shadow.innerHTML = `
<style>
  .panel{display:flex;flex-direction:column;width:100%;height:100%;overflow:hidden;
    background:#f6f8fb;border:1px solid #d5dde8;border-radius:12px;
    box-shadow:0 12px 40px rgba(15,23,42,.28),0 2px 8px rgba(15,23,42,.16);
    font-family:-apple-system,BlinkMacSystemFont,"Segoe UI","PingFang SC","Microsoft YaHei",sans-serif;
    color:#0f172a;font-size:12px;}
  .head{display:flex;align-items:center;gap:7px;min-height:42px;padding:0 8px;
    background:#0f172a;color:#fff;cursor:move;user-select:none;flex-shrink:0;}
  .logo{width:22px;height:22px;border-radius:6px;pointer-events:none;}
  .title{font-size:12px;font-weight:600;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;pointer-events:none;}
  .dot{width:8px;height:8px;min-width:8px;border-radius:50%;background:#8b98a9;}
  .dot.ok{background:#34d399;} .dot.bad{background:#f87171;}
  .spacer{flex:1;}
  .head button{border:0;border-radius:6px;background:rgba(255,255,255,.12);color:#e6ebf2;
    font:inherit;font-size:13px;line-height:1;width:26px;height:26px;cursor:pointer;padding:0;}
  .head button:hover{background:rgba(255,255,255,.26);}
  .body{display:flex;flex-direction:column;flex:1;min-height:0;}
  .panel.minimized .body{display:none;}
  .notice{display:none;padding:7px 9px;font-size:11px;line-height:1.45;background:#fff7ed;
    color:#b45309;border-bottom:1px solid #fed7aa;flex-shrink:0;}
  .notice.show{display:block;}
  .notice button{border:0;background:none;color:#b45309;text-decoration:underline;
    cursor:pointer;font:inherit;font-size:11px;padding:0;}
  .tabs{display:flex;background:#fff;border-bottom:1px solid #e7ecf3;padding:4px 0;min-height:40px;flex-shrink:0;}
  .tab{flex:1 1 0;min-width:0;margin:0 2px;border:0;border-radius:8px;background:transparent;
    color:#526071;font:inherit;font-size:11px;line-height:1;cursor:pointer;white-space:nowrap;padding:0 2px;}
  .tab:hover{background:#f2f6fc;} .tab.active{background:#0d9488;color:#fff;}
  iframe{flex:1 1 0;width:100%;border:0;background:#f6f8fb;min-height:0;}
  .foot{display:flex;align-items:center;gap:8px;min-height:28px;padding:0 9px;background:#fff;
    border-top:1px solid #e7ecf3;color:#8b98a9;font-size:10px;flex-shrink:0;}
  .foot .hostname{flex:1;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;}
  .foot button{border:0;background:none;color:#0d9488;font:inherit;font-size:10px;cursor:pointer;padding:3px;}
  .resize{position:absolute;right:0;bottom:0;width:18px;height:18px;cursor:nwse-resize;
    background:linear-gradient(135deg,transparent 55%,#8b98a9 55%,#8b98a9 62%,transparent 62%,
      transparent 75%,#8b98a9 75%,#8b98a9 82%,transparent 82%);}
  .panel.minimized .resize{display:none;}
</style>
<div class="panel" id="panel">
  <div class="head" id="head">
    <img class="logo" id="logo" alt="">
    <span class="title">Entropy 控制台 · 浮窗</span>
    <span class="dot" id="dot"></span>
    <div class="spacer"></div>
    <button id="min" title="最小化 / 还原">—</button>
    <button id="settings" title="设置">⚙</button>
    <button id="close" title="关闭">×</button>
  </div>
  <div class="body">
    <div class="notice" id="notice"></div>
    <div class="tabs" id="tabs"></div>
    <iframe id="frame" title="Entropy 控制台" allow="clipboard-read; clipboard-write"></iframe>
    <div class="foot">
      <span class="hostname" id="hostname"></span>
      <button id="refresh">⟳ 刷新</button>
      <button id="openTab">浏览器打开 ↗</button>
    </div>
  </div>
  <div class="resize" id="resize" title="拖动缩放"></div>
</div>`;

  const $ = (id) => shadow.getElementById(id);
  const panel = $('panel');
  const head = $('head');
  const notice = $('notice');
  const tabsEl = $('tabs');
  const frame = $('frame');
  const dot = $('dot');
  const hostname = $('hostname');
  const resize = $('resize');
  try { $('logo').src = chrome.runtime.getURL('icons/icon-32.png'); } catch (e) { /* ignore */ }

  let settings = Object.assign({}, C.DEFAULT_SETTINGS);
  let currentTab = 0;
  let disposed = false;

  function renderTabs() {
    tabsEl.innerHTML = '';
    C.TABS.forEach((tab, i) => {
      const b = document.createElement('button');
      b.className = 'tab' + (i === currentTab ? ' active' : '');
      b.textContent = tab.label;
      b.title = tab.label + ' · ' + tab.path;
      b.addEventListener('click', () => selectTab(i));
      tabsEl.appendChild(b);
    });
  }

  function loadFrame(url) {
    if (!url) return;
    if (frame.src === url) {
      frame.src = 'about:blank';
      requestAnimationFrame(() => { if (!disposed) frame.src = url; });
    } else {
      frame.src = url;
    }
  }

  function selectTab(i, force) {
    if (disposed) return;
    if (i === currentTab && !force) return;
    currentTab = i;
    renderTabs();
    loadFrame(C.urlFor(settings, i));
    C.saveSettings({ lastTab: i });
  }

  function setNotice(text) {
    if (!text) {
      notice.classList.remove('show');
      notice.textContent = '';
      return;
    }
    notice.textContent = '';
    const span = document.createElement('span');
    span.textContent = text + ' ';
    const btn = document.createElement('button');
    btn.textContent = '现在设置';
    btn.addEventListener('click', () => chrome.runtime.sendMessage({ type: 'openOptions' }));
    notice.appendChild(span);
    notice.appendChild(btn);
    notice.classList.add('show');
  }

  async function checkStatus() {
    if (disposed) return;
    dot.className = 'dot';
    dot.title = '正在检测连接…';
    if (settings.autoAuth !== false && !C.hasCredentials(settings)) {
      dot.className = 'dot bad';
      dot.title = '尚未配置 Basic Auth 账号密码';
      setNotice('首次使用：请先填写服务器的 Basic Auth 账号密码。');
      return;
    }
    try {
      const res = await chrome.runtime.sendMessage({ type: 'testConnection' });
      if (disposed) return;
      if (res && res.ok) {
        dot.className = 'dot ok';
        dot.title = '已连接（HTTP ' + res.status + '）';
        setNotice('');
      } else if (res && res.status === 401) {
        dot.className = 'dot bad';
        dot.title = '认证失败（401），请检查账号密码';
        setNotice('认证失败（401）：请检查设置里的账号密码。');
      } else {
        dot.className = 'dot bad';
        dot.title = '无法连接：' + (res && (res.error || res.status) || 'unknown');
        setNotice('');
      }
    } catch (e) {
      if (disposed) return;
      dot.className = 'dot bad';
      dot.title = '无法连接：' + e;
      setNotice('');
    }
  }

  function clampIntoViewport() {
    const isMin = host.dataset.minimized === '1';
    const curW = parseInt(host.style.width, 10) || DEFAULT_RECT.width;
    const curH = parseInt(host.style.height, 10) || DEFAULT_RECT.height;
    const w = clamp(curW, 300, Math.max(300, window.innerWidth));
    const h = isMin ? 42 : clamp(curH, 200, Math.max(200, window.innerHeight));
    host.style.width = w + 'px';
    host.style.height = h + 'px';
    const left = parseInt(host.style.left, 10) || 0;
    const top = parseInt(host.style.top, 10) || 0;
    host.style.left = clamp(left, 0, Math.max(0, window.innerWidth - w)) + 'px';
    host.style.top = clamp(top, 0, Math.max(0, window.innerHeight - h)) + 'px';
  }

  function applyRect(rect) {
    if (!rect) {
      clampIntoViewport();
      return;
    }
    const w = clamp(Number(rect.width) || DEFAULT_RECT.width, 300, Math.max(300, window.innerWidth));
    const h = clamp(Number(rect.height) || DEFAULT_RECT.height, 200, Math.max(200, window.innerHeight));
    host.dataset.prevHeight = h + 'px';
    host.style.width = w + 'px';
    host.style.height = h + 'px';
    host.style.left = clamp(Number(rect.left) || DEFAULT_RECT.left, 0, Math.max(0, window.innerWidth - w)) + 'px';
    host.style.top = clamp(Number(rect.top) || DEFAULT_RECT.top, 0, Math.max(0, window.innerHeight - h)) + 'px';
  }

  function saveRect() {
    // Preserve the unminimized height so minimizing never overwrites floatRect.height with 42px.
    const isMin = host.dataset.minimized === '1';
    const rawH = isMin
      ? (parseInt(host.dataset.prevHeight, 10) || DEFAULT_RECT.height)
      : (parseInt(host.style.height, 10) || DEFAULT_RECT.height);
    const rect = {
      left: parseInt(host.style.left, 10) || 0,
      top: parseInt(host.style.top, 10) || 0,
      width: parseInt(host.style.width, 10) || DEFAULT_RECT.width,
      height: Math.max(200, rawH),
    };
    chrome.storage.local.set({ floatRect: rect });
  }

  let drag = null;
  function onMove(e) {
    if (!drag) return;
    if (drag.mode === 'move') {
      const w = parseInt(host.style.width, 10) || DEFAULT_RECT.width;
      const h = parseInt(host.style.height, 10) || DEFAULT_RECT.height;
      host.style.left = clamp(drag.left + e.clientX - drag.x, 0, Math.max(0, window.innerWidth - w)) + 'px';
      host.style.top = clamp(drag.top + e.clientY - drag.y, 0, Math.max(0, window.innerHeight - h)) + 'px';
    } else {
      const left = parseInt(host.style.left, 10) || 0;
      const top = parseInt(host.style.top, 10) || 0;
      const w = clamp(drag.w + e.clientX - drag.x, 300, Math.max(300, window.innerWidth - left));
      const h = clamp(drag.h + e.clientY - drag.y, 200, Math.max(200, window.innerHeight - top));
      host.style.width = w + 'px';
      host.style.height = h + 'px';
      host.dataset.prevHeight = h + 'px';
    }
  }
  function endDrag() {
    if (!drag) return;
    drag = null;
    frame.style.pointerEvents = '';
    document.removeEventListener('pointermove', onMove, true);
    document.removeEventListener('pointerup', endDrag, true);
    document.removeEventListener('pointercancel', endDrag, true);
    window.removeEventListener('blur', endDrag);
    saveRect();
  }
  function startDrag(e, mode) {
    e.preventDefault();
    drag = {
      mode: mode, x: e.clientX, y: e.clientY,
      left: parseInt(host.style.left, 10) || 0,
      top: parseInt(host.style.top, 10) || 0,
      w: parseInt(host.style.width, 10) || DEFAULT_RECT.width,
      h: parseInt(host.style.height, 10) || DEFAULT_RECT.height,
    };
    // Prevent the cross-origin iframe from swallowing pointermove/pointerup during drag/resize.
    frame.style.pointerEvents = 'none';
    document.addEventListener('pointermove', onMove, true);
    document.addEventListener('pointerup', endDrag, true);
    document.addEventListener('pointercancel', endDrag, true);
    window.addEventListener('blur', endDrag);
  }

  head.addEventListener('pointerdown', (e) => {
    if (e.target.closest && e.target.closest('button')) return;
    startDrag(e, 'move');
  });
  resize.addEventListener('pointerdown', (e) => { e.stopPropagation(); startDrag(e, 'resize'); });

  function onWindowResize() {
    if (!disposed) clampIntoViewport();
  }
  window.addEventListener('resize', onWindowResize);

  function onRuntimeMessage(msg) {
    if (msg && msg.type === 'entropy-close-float') destroy();
  }

  function onStorageChanged(changes, area) {
    if (disposed || area !== 'local') return;
    if (changes.baseUrl || changes.user || changes.pass || changes.autoAuth || changes.allowFraming) {
      (async () => {
        await chrome.runtime.sendMessage({ type: 'ensureRules' });
        if (disposed) return;
        const s = await C.getSettings();
        if (disposed) return;
        settings = s;
        hostname.textContent = C.hostOf(settings.baseUrl) || settings.baseUrl;
        if (settings.autoAuth === false || C.hasCredentials(settings)) {
          selectTab(Math.max(0, Math.min(C.TABS.length - 1, Number(s.lastTab) || 0)), true);
        } else {
          frame.src = 'about:blank';
        }
        checkStatus();
      })();
    }
  }

  function destroy() {
    if (disposed) return;
    disposed = true;
    if (drag) endDrag();
    saveRect();
    window.removeEventListener('resize', onWindowResize);
    chrome.runtime.onMessage.removeListener(onRuntimeMessage);
    chrome.storage.onChanged.removeListener(onStorageChanged);
    host.remove();
  }

  $('min').addEventListener('click', () => {
    if (host.dataset.minimized === '1') {
      host.style.height = host.dataset.prevHeight || DEFAULT_RECT.height + 'px';
      panel.classList.remove('minimized');
      host.dataset.minimized = '0';
      clampIntoViewport();
    } else {
      host.dataset.prevHeight = host.style.height || (DEFAULT_RECT.height + 'px');
      host.style.height = '42px';
      panel.classList.add('minimized');
      host.dataset.minimized = '1';
    }
    saveRect();
  });
  $('close').addEventListener('click', destroy);
  $('settings').addEventListener('click', () => chrome.runtime.sendMessage({ type: 'openOptions' }));
  $('refresh').addEventListener('click', () => {
    loadFrame(C.urlFor(settings, currentTab));
    checkStatus();
  });
  $('openTab').addEventListener('click', () => {
    chrome.runtime.sendMessage({ type: 'openTab', url: C.urlFor(settings, currentTab) });
  });

  chrome.runtime.onMessage.addListener(onRuntimeMessage);
  chrome.storage.onChanged.addListener(onStorageChanged);

  chrome.storage.local.get(
    Object.assign({}, C.DEFAULT_SETTINGS, { floatRect: null }),
    async (s) => {
      if (disposed) return;
      settings = s;
      hostname.textContent = C.hostOf(settings.baseUrl) || settings.baseUrl;
      applyRect(s.floatRect);
      currentTab = Math.max(0, Math.min(C.TABS.length - 1, Number(s.lastTab) || 0));
      renderTabs();
      if (settings.autoAuth !== false && !C.hasCredentials(settings)) {
        checkStatus();
        return;
      }
      await chrome.runtime.sendMessage({ type: 'ensureRules' });
      if (disposed) return;
      loadFrame(C.urlFor(settings, currentTab));
      checkStatus();
    }
  );
})();
