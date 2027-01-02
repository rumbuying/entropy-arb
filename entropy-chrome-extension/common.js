/* Shared constants & helpers. Loaded by the service worker via importScripts(),
   by extension pages via <script src>, and injected before floating.js.
   Idempotent so re-injection into the same isolated world never throws. */
/* global chrome */
var EntropyCommon = globalThis.EntropyCommon || (() => {
  'use strict';

  const DEFAULT_SETTINGS = {
    baseUrl: 'https://taoli.coinfetcher.xyz',
    user: '',
    pass: '',
    clickBehavior: 'popup',   // popup | sidepanel | floating
    autoAuth: true,           // inject Basic Auth via declarativeNetRequest
    allowFraming: true,       // strip X-Frame-Options / CSP on sub_frame
    lastTab: 0,
  };

  const TABS = [
    { label: '门户', path: '/' },
    { label: '总账本', path: '/ledger/' },
    { label: '套利', path: '/arb/' },
    { label: '网格', path: '/grid/' },
    { label: '清算', path: '/mev/' },
    { label: '做市', path: '/mm/' },
    { label: '动量', path: '/cta/' },
    { label: '通知', path: '/ledger/notifications' },
  ];

  const RULE_IDS = [1, 2, 3];
  const HTTP_RESOURCE_TYPES = [
    'main_frame', 'sub_frame', 'stylesheet', 'script', 'image', 'font',
    'object', 'xmlhttprequest', 'ping', 'csp_report', 'media', 'other',
  ];

  function normalizeBase(raw) {
    let s = (raw || '').trim();
    if (!s) s = DEFAULT_SETTINGS.baseUrl;
    if (!/^https?:\/\//i.test(s)) s = 'https://' + s;
    return s.replace(/\/+$/, '');
  }

  function originOf(baseUrl) {
    try {
      const u = new URL(normalizeBase(baseUrl));
      if (u.protocol !== 'http:' && u.protocol !== 'https:') return '';
      return u.origin;
    } catch (e) {
      return '';
    }
  }

  function hostOf(baseUrl) {
    try {
      return new URL(normalizeBase(baseUrl)).host;
    } catch (e) {
      return '';
    }
  }

  function urlFor(settings, index) {
    const i = Math.max(0, Math.min(TABS.length - 1, Number(index) || 0));
    return normalizeBase(settings.baseUrl) + TABS[i].path;
  }

  function basicHeader(settings) {
    const bytes = new TextEncoder().encode((settings.user || '') + ':' + (settings.pass || ''));
    let binary = '';
    bytes.forEach((b) => { binary += String.fromCharCode(b); });
    return 'Basic ' + btoa(binary);
  }

  function hasCredentials(settings) {
    return Boolean(settings && settings.user) && Boolean(settings && settings.pass);
  }

  function buildRules(settings) {
    const origin = originOf(settings.baseUrl);
    if (!origin) return [];
    // Exact scheme + host + port anchor: never sends HTTPS credentials over HTTP
    // and never leaks credentials to subdomains or sibling ports.
    const exactHttpFilter = '|' + origin + '/';
    const rules = [];
    if (settings.autoAuth !== false && hasCredentials(settings)) {
      const authVal = basicHeader(settings);
      rules.push({
        id: 1,
        priority: 1,
        action: {
          type: 'modifyHeaders',
          requestHeaders: [
            { header: 'Authorization', operation: 'set', value: authVal },
          ],
        },
        condition: { urlFilter: exactHttpFilter, resourceTypes: HTTP_RESOURCE_TYPES },
      });
      // Also support WebSocket upgrades on the exact matching ws/wss origin.
      const wsOrigin = origin.replace(/^http/i, 'ws');
      rules.push({
        id: 3,
        priority: 1,
        action: {
          type: 'modifyHeaders',
          requestHeaders: [
            { header: 'Authorization', operation: 'set', value: authVal },
          ],
        },
        condition: { urlFilter: '|' + wsOrigin + '/', resourceTypes: ['websocket'] },
      });
    }
    if (settings.allowFraming !== false) {
      rules.push({
        id: 2,
        priority: 1,
        action: {
          type: 'modifyHeaders',
          responseHeaders: [
            { header: 'X-Frame-Options', operation: 'remove' },
            { header: 'Content-Security-Policy', operation: 'remove' },
            { header: 'Content-Security-Policy-Report-Only', operation: 'remove' },
          ],
        },
        // Only strip framing headers for embedded sub_frames; keep main_frame CSP intact.
        condition: { urlFilter: exactHttpFilter, resourceTypes: ['sub_frame'] },
      });
    }
    return rules;
  }

  function getSettings() {
    return chrome.storage.local.get(DEFAULT_SETTINGS);
  }

  function saveSettings(patch) {
    return chrome.storage.local.set(patch);
  }

  return {
    DEFAULT_SETTINGS, TABS, RULE_IDS, HTTP_RESOURCE_TYPES,
    normalizeBase, originOf, hostOf, urlFor, basicHeader, hasCredentials,
    buildRules, getSettings, saveSettings,
  };
})();
globalThis.EntropyCommon = EntropyCommon;
