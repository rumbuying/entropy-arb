/* Shared console UI for the toolbar popup and the Chrome side panel. */
(function () {
  'use strict';
  /* global chrome, EntropyCommon */
  const C = EntropyCommon;
  const mode = document.body.dataset.mode || 'popup';
  const isPopup = mode === 'popup';

  const frame = document.getElementById('frame');
  const tabsEl = document.getElementById('tabs');
  const statusEl = document.getElementById('status');
  const notice = document.getElementById('notice');
  const footHost = document.getElementById('foot-host');
  const toast = document.getElementById('toast');
  const btnSide = document.getElementById('btn-side');
  const btnPopup = document.getElementById('btn-popup');
  const btnFloat = document.getElementById('btn-float');
  const btnRefresh = document.getElementById('btn-refresh');
  const btnSettings = document.getElementById('btn-settings');
  const btnOpenTab = document.getElementById('btn-open-tab');

  let settings = null;
  let currentTab = 0;
  let toastTimer = null;

  function showToast(text) {
    toast.textContent = text;
    toast.classList.add('show');
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => toast.classList.remove('show'), 2600);
  }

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
      requestAnimationFrame(() => { frame.src = url; });
    } else {
      frame.src = url;
    }
  }

  function selectTab(i, force) {
    if (!settings) return;
    if (i === currentTab && !force) return;
    currentTab = i;
    renderTabs();
    loadFrame(C.urlFor(settings, i));
    C.saveSettings({ lastTab: i });
  }

  function refresh() {
    if (!settings) return;
    loadFrame(C.urlFor(settings, currentTab));
    checkStatus();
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
    btn.id = 'notice-settings';
    btn.textContent = '现在设置';
    btn.addEventListener('click', () => chrome.runtime.openOptionsPage());
    notice.appendChild(span);
    notice.appendChild(btn);
    notice.classList.add('show');
  }

  async function checkStatus() {
    statusEl.className = '';
    statusEl.title = '正在检测连接…';
    if (settings && settings.autoAuth !== false && !C.hasCredentials(settings)) {
      statusEl.className = 'bad';
      statusEl.title = '尚未配置 Basic Auth 账号密码';
      setNotice('首次使用：请先填写服务器的 Basic Auth 账号密码。');
      return;
    }
    try {
      const res = await chrome.runtime.sendMessage({ type: 'testConnection' });
      if (res && res.ok) {
        statusEl.className = 'ok';
        statusEl.title = '已连接（HTTP ' + res.status + '）';
        setNotice('');
      } else if (res && res.status === 401) {
        statusEl.className = 'bad';
        statusEl.title = '认证失败（401），请检查设置里的账号密码';
        setNotice('认证失败（401）：请检查设置里的 Basic Auth 账号密码。');
      } else if (res && res.status === 403) {
        statusEl.className = 'bad';
        statusEl.title = '访问被拒绝（403）：请检查服务器 Origin 白名单';
        setNotice('访问被拒绝（403）：请检查服务器地址或 Nginx Origin 白名单。');
      } else {
        statusEl.className = 'bad';
        statusEl.title = '无法连接：' + (res && (res.error || res.status) || 'unknown');
        setNotice('');
      }
    } catch (e) {
      statusEl.className = 'bad';
      statusEl.title = '无法连接：' + e;
      setNotice('');
    }
  }

  async function activeTabId() {
    const tabs = await chrome.tabs.query({ active: true, currentWindow: true });
    return tabs.length ? tabs[0].id : undefined;
  }

  btnSide.addEventListener('click', async () => {
    const tabId = await activeTabId();
    if (tabId == null) {
      showToast('未找到活动标签页');
      return;
    }
    try {
      await chrome.sidePanel.open({ tabId: tabId });
      if (isPopup) window.close();
    } catch (e) {
      showToast('打开侧边栏失败：' + (e.message || e));
    }
  });

  btnPopup.addEventListener('click', async () => {
    // chrome.action.openPopup() requires Chrome 127+ and a user gesture.
    try {
      await chrome.action.openPopup();
    } catch (e) {
      showToast('当前 Chrome 不支持从侧边栏打开弹窗');
    }
  });

  btnFloat.addEventListener('click', async () => {
    const res = await chrome.runtime.sendMessage({ type: 'openFloating' });
    if (res && res.ok) {
      showToast('已在当前页面显示浮窗');
      if (isPopup) setTimeout(() => window.close(), 500);
    } else {
      showToast('浮窗打开失败：' + (res && res.error || '未知错误'));
    }
  });

  btnRefresh.addEventListener('click', refresh);
  btnSettings.addEventListener('click', () => chrome.runtime.openOptionsPage());
  btnOpenTab.addEventListener('click', () => {
    if (!settings) return;
    chrome.tabs.create({ url: C.urlFor(settings, currentTab) });
  });

  chrome.storage.onChanged.addListener((changes, area) => {
    if (area !== 'local' || !settings) return;
    if (changes.baseUrl || changes.user || changes.pass || changes.autoAuth || changes.allowFraming) {
      (async () => {
        // Wait for background worker to finish updating DNR rules before reloading iframe.
        await chrome.runtime.sendMessage({ type: 'ensureRules' });
        const s = await C.getSettings();
        settings = s;
        footHost.textContent = C.hostOf(settings.baseUrl) || settings.baseUrl;
        if (settings.autoAuth === false || C.hasCredentials(settings)) {
          selectTab(currentTab, true);
        } else {
          frame.src = 'about:blank';
        }
        checkStatus();
      })();
    }
  });

  (async () => {
    const s = await C.getSettings();
    settings = s;
    currentTab = Math.max(0, Math.min(C.TABS.length - 1, Number(s.lastTab) || 0));
    footHost.textContent = C.hostOf(settings.baseUrl) || settings.baseUrl;
    renderTabs();
    if (!isPopup) btnSide.hidden = true;
    if (isPopup) btnPopup.hidden = true;
    if (settings.autoAuth !== false && !C.hasCredentials(settings)) {
      // Avoid firing an unauthenticated iframe load that triggers Chrome's native login popup.
      checkStatus();
      return;
    }
    await chrome.runtime.sendMessage({ type: 'ensureRules' });
    loadFrame(C.urlFor(settings, currentTab));
    checkStatus();
  })();
})();
