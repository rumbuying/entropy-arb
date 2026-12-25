/* Options page: server address, Basic Auth credentials, click behavior. */
(function () {
  'use strict';
  /* global chrome, EntropyCommon */
  const C = EntropyCommon;
  const $ = (id) => document.getElementById(id);
  let clearTimer = null;

  function fill(s) {
    $('baseUrl').value = s.baseUrl;
    $('user').value = s.user;
    $('pass').value = s.pass;
    $('autoAuth').checked = s.autoAuth !== false;
    $('allowFraming').checked = s.allowFraming !== false;
    const radio = document.querySelector('input[name="clickBehavior"][value="' + s.clickBehavior + '"]');
    if (radio) radio.checked = true;
  }

  function collect() {
    const behavior = document.querySelector('input[name="clickBehavior"]:checked');
    return {
      baseUrl: C.normalizeBase($('baseUrl').value),
      user: $('user').value.trim(),
      pass: $('pass').value,
      autoAuth: $('autoAuth').checked,
      allowFraming: $('allowFraming').checked,
      clickBehavior: behavior ? behavior.value : 'popup',
    };
  }

  function result(text, ok) {
    clearTimeout(clearTimer);
    const el = $('result');
    el.textContent = text;
    el.className = ok === true ? 'ok' : (ok === false ? 'bad' : '');
  }

  async function saveAndApply() {
    const data = collect();
    $('baseUrl').value = data.baseUrl;
    const res = await chrome.runtime.sendMessage({ type: 'saveAndApply', settings: data });
    if (!res || !res.ok) {
      throw new Error(res && res.error || '保存失败');
    }
    return data;
  }

  $('save').addEventListener('click', async () => {
    try {
      await saveAndApply();
      result('已保存，规则已即时生效', true);
      clearTimer = setTimeout(() => result(''), 3500);
    } catch (e) {
      result('保存失败：' + (e.message || e), false);
    }
  });

  $('test').addEventListener('click', async () => {
    result('正在测试…');
    try {
      // Save and await DNR rule update before probing so there is no race condition.
      await saveAndApply();
      const res = await chrome.runtime.sendMessage({ type: 'testConnection' });
      if (res && res.ok) {
        result('连接成功（HTTP ' + res.status + '）', true);
      } else if (res && res.status === 401) {
        result('认证失败 401：账号密码不对或未启用自动注入', false);
      } else if (res && res.status === 403) {
        result('访问被拒绝 403：请检查 Nginx Origin 白名单', false);
      } else {
        result('连接失败：' + (res && (res.error || res.status) || 'unknown'), false);
      }
    } catch (e) {
      result('连接失败：' + (e.message || e), false);
    }
  });

  C.getSettings().then(fill);
})();
