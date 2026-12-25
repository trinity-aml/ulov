/*
 * Shared shell for the Ulov pages: one theme mechanism and one navigation.
 *
 * Loaded with `defer` from index.html, stats.html and settings.html. The
 * anti-flash part is NOT here — it has to run before the first paint, so each
 * page keeps an identical inline snippet in <head>; see themeBootSnippet below
 * for the text it must match.
 */
(function () {
  'use strict';

  var THEME_KEY = 'theme';

  /* ------------------------------------------------------------- theme --
   * The pages already agreed on Tailwind's `class` strategy (a `dark` class on
   * <html>), so every existing dark: utility keeps working untouched. What they
   * did not agree on was reading the stored choice back: stats and settings had
   * the boot snippet, index.html did not, so a theme picked on one page was
   * ignored by the other two until the browser was restarted.
   */
  function prefersDark() {
    return window.matchMedia && window.matchMedia('(prefers-color-scheme: dark)').matches;
  }

  function stored() {
    try {
      return localStorage.getItem(THEME_KEY);
    } catch (e) {
      // Private mode, or site data blocked. Fall back to the system setting.
      return null;
    }
  }

  function isDark() {
    return document.documentElement.classList.contains('dark');
  }

  function apply(dark) {
    document.documentElement.classList.toggle('dark', dark);
    var meta = document.querySelector('meta[name="theme-color"]');
    if (meta) meta.setAttribute('content', dark ? '#0a0a0f' : '#f9fafb');
    document.querySelectorAll('[data-theme-icon="moon"]').forEach(function (el) {
      el.classList.toggle('hidden', !dark);
    });
    document.querySelectorAll('[data-theme-icon="sun"]').forEach(function (el) {
      el.classList.toggle('hidden', dark);
    });
  }

  function toggleTheme() {
    var dark = !isDark();
    apply(dark);
    try {
      localStorage.setItem(THEME_KEY, dark ? 'dark' : 'light');
    } catch (e) {
      // Nothing to do — the choice just will not survive the reload.
    }
  }

  /* ------------------------------------------------------------- shell --
   * One definition of the navigation, rendered into
   * <header id="appHeader" data-page="..."> on every page. It is a side panel on
   * a desktop and a bottom bar on a phone — the same DOM either way, restyled by
   * a media query, so a page never has to know which shape it is in.
   *
   * Before this, index linked to /stats and /settings while both of those linked
   * only back to "/", so there was no route from statistics to settings without
   * passing through the search page.
   */
  var ICON = {
    search: '<circle cx="11" cy="11" r="7"></circle><path d="M20 20l-3.5-3.5"></path>',
    trackers: '<rect x="3" y="4" width="18" height="7" rx="2"></rect><rect x="3" y="14" width="18" height="7" rx="2"></rect><path d="M7 7.5h.01M7 17.5h.01"></path>',
    stats: '<path d="M4 20V10M10 20V4M16 20v-7M22 20H2"></path>',
    schedule: '<circle cx="12" cy="13" r="8"></circle><path d="M12 9v4l2.5 1.5M9 2h6"></path>',
    settings: '<circle cx="12" cy="12" r="3"></circle><path d="M19.4 15a1.7 1.7 0 00.3 1.9l.1.1a2 2 0 11-2.8 2.8l-.1-.1a1.7 1.7 0 00-1.9-.3 1.7 1.7 0 00-1 1.5V21a2 2 0 11-4 0v-.1A1.7 1.7 0 008 19.4a1.7 1.7 0 00-1.9.3l-.1.1a2 2 0 11-2.8-2.8l.1-.1a1.7 1.7 0 00.3-1.9 1.7 1.7 0 00-1.5-1H2a2 2 0 110-4h.1A1.7 1.7 0 004.6 8a1.7 1.7 0 00-.3-1.9l-.1-.1a2 2 0 112.8-2.8l.1.1a1.7 1.7 0 001.9.3H9a1.7 1.7 0 001-1.5V2a2 2 0 114 0v.1a1.7 1.7 0 001 1.5 1.7 1.7 0 001.9-.3l.1-.1a2 2 0 112.8 2.8l-.1.1a1.7 1.7 0 00-.3 1.9V9a1.7 1.7 0 001.5 1H22a2 2 0 110 4h-.1a1.7 1.7 0 00-1.5 1z"></path>'
  };

  var NAV = [
    { group: 'Работа' },
    { id: 'search', href: '/', label: 'Поиск' },
    { id: 'trackers', href: '/trackers', label: 'Трекеры', badge: true },
    { id: 'stats', href: '/stats', label: 'Статистика' },
    { group: 'Система' },
    { id: 'schedule', href: '/schedule', label: 'Расписание' },
    { id: 'settings', href: '/settings', label: 'Настройки' }
  ];

  function svg(path, size) {
    return '<svg width="' + size + '" height="' + size + '" viewBox="0 0 24 24" fill="none" ' +
      'stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" ' +
      'aria-hidden="true">' + path + '</svg>';
  }

  var MOON_ICON = '<svg data-theme-icon="moon" width="17" height="17" viewBox="0 0 24 24" fill="none" ' +
    'stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">' +
    '<path d="M21 12.8A9 9 0 1111.2 3a7 7 0 009.8 9.8z"></path></svg>';

  var SUN_ICON = '<svg data-theme-icon="sun" width="17" height="17" viewBox="0 0 24 24" fill="none" ' +
    'stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">' +
    '<circle cx="12" cy="12" r="4"></circle>' +
    '<path d="M12 2v2M12 20v2M2 12h2M20 12h2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M19.1 4.9l-1.4 1.4M6.3 17.7l-1.4 1.4"></path></svg>';

  function navHTML(page) {
    return NAV.map(function (item) {
      if (item.group) return '<div class="app-nav-title">' + item.group + '</div>';
      var current = item.id === page ? ' aria-current="page"' : '';
      var badge = item.badge ? '<span class="app-badge" data-attention hidden></span>' : '';
      return '<a href="' + item.href + '"' + current + ' title="' + item.label + '">' +
        svg(ICON[item.id], 18) +
        '<span class="app-nav-label">' + item.label + '</span>' + badge + '</a>';
    }).join('');
  }

  function renderHeader() {
    var host = document.getElementById('appHeader');
    if (!host) return;

    host.innerHTML =
      '<div class="app-shell">' +
        '<a class="app-brand" href="/" aria-label="Ulov — на главную">' +
          '<img class="app-brand-mark" src="/img/logo.svg" width="40" height="40" alt="">' +
          '<span class="app-brand-text">' +
            '<span class="app-brand-name">Ulov</span>' +
            '<span class="app-brand-version" data-version></span>' +
          '</span>' +
        '</a>' +
        '<nav class="app-nav" aria-label="Разделы">' + navHTML(host.getAttribute('data-page') || '') + '</nav>' +
        '<div class="app-spacer"></div>' +
        '<div class="app-foot">' +
          '<span class="app-dot" data-health></span>' +
          '<span class="app-foot-text">' +
            '<span class="app-foot-line" data-health-text>Проверка…</span>' +
            '<span class="app-foot-sub" data-lastdb></span>' +
          '</span>' +
          '<button type="button" class="app-icon-btn" data-action="toggle-theme" ' +
            'aria-label="Сменить тему" title="Сменить тему">' + MOON_ICON + SUN_ICON + '</button>' +
        '</div>' +
      '</div>';

    document.documentElement.classList.add('has-shell');

    host.addEventListener('click', function (ev) {
      if (ev.target.closest('[data-action="toggle-theme"]')) toggleTheme();
    });
  }

  /* Everything below is best-effort: the shell must render and navigate whether
   * or not these answer, so each failure is swallowed and simply leaves its slot
   * as it was. */
  function fillOne(url, apply) {
    fetch(url, withKeys({ headers: { Accept: 'application/json' } }))
      .then(function (r) { return r.ok ? r.json() : Promise.reject(r.status); })
      .then(apply)
      .catch(function () { });
  }

  function set(sel, text) {
    var el = document.querySelector('#appHeader [' + sel + ']');
    if (el) el.textContent = text;
  }

  function fillStatus() {
    fillOne('/version', function (d) { set('data-version', d.version || ''); });
    fillOne('/lastupdatedb', function (d) {
      if (d.lastupdatedb) set('data-lastdb', 'база: ' + d.lastupdatedb);
    });
    fillOne('/health', function (d) {
      var ok = String(d.status || '').toUpperCase() === 'OK';
      var dot = document.querySelector('#appHeader [data-health]');
      if (dot) dot.classList.toggle('app-dot--down', !ok);
      set('data-health-text', ok ? 'Служба работает' : 'Служба не отвечает');
    });
    // The one number worth carrying onto every page: how many parsers need a
    // human. Without it a dead tracker stays invisible until someone opens the
    // trackers page or the log.
    fillOne('/stats/parsers', function (d) {
      // The verdict is the server's (`t.health.attention`). This used to
      // re-derive it from the raw run, and it had already drifted from the
      // trackers page — it counted `failed > 0` while the page did not — and
      // neither knew that an authorisation failure older than the last
      // successful login is superseded. One decision, two renderers.
      var n = 0;
      (d.trackers || []).forEach(function (t) {
        if (t.health && t.health.attention) n++;
      });
      var badge = document.querySelector('#appHeader [data-attention]');
      if (!badge) return;
      badge.textContent = n;
      badge.hidden = n === 0;
      badge.title = n + ' трекер(ов) требуют внимания';
    });
  }

  /* -------------------------------------------------------------- keys --
   * `apikey` и `devkey` из настроек. Без них сервер отвечает 401, и страница
   * настроек, на которой ключ только что задали, больше не открылась бы. Поэтому
   * страницы обращаются к серверу через App.fetch: он добавляет сохранённые в
   * браузере ключи, а на 401 спрашивает их и повторяет запрос.
   */
  function readKey(name) {
    try { return localStorage.getItem(name) || ''; } catch (e) { return ''; }
  }

  function saveKey(name, value) {
    try {
      if (value) localStorage.setItem(name, value);
      else localStorage.removeItem(name);
    } catch (e) { /* ключ не переживёт перезагрузку страницы */ }
  }

  function withKeys(opts) {
    var out = Object.assign({}, opts);
    out.headers = Object.assign({}, out.headers);
    [['api_key', 'X-Api-Key'], ['dev_key', 'X-Dev-Key']].forEach(function (k) {
      var v = readKey(k[0]);
      // Другие знаки в заголовок не поставить: fetch бросил бы исключение.
      if (/^[\x21-\x7e]+$/.test(v)) out.headers[k[1]] = v;
    });
    return out;
  }

  var asking = null;

  // Окно с ключами; true — ключи введены. Одно на все запросы, получившие 401.
  function askKeys() {
    if (asking) return asking;
    asking = new Promise(function (resolve) {
      var box = document.createElement('div');
      box.className = 'fixed inset-0 z-[100]';
      box.setAttribute('role', 'dialog');
      box.setAttribute('aria-modal', 'true');
      var input = 'w-full px-4 py-3 mb-4 bg-gray-100 dark:bg-gray-800 border border-gray-300 dark:border-gray-600 rounded-xl text-gray-900 dark:text-gray-100';
      box.innerHTML =
        '<div class="absolute inset-0 bg-black/60"></div>' +
        '<div class="relative flex min-h-full items-center justify-center p-4">' +
          '<form class="w-full max-w-md rounded-2xl bg-white dark:bg-gray-900 border border-gray-200 dark:border-gray-700 shadow-2xl p-6">' +
            '<h2 class="text-xl font-semibold text-gray-900 dark:text-gray-100 mb-4">Нужен ключ</h2>' +
            '<p class="text-sm text-gray-600 dark:text-gray-400 mb-4">Сервер отвечает только с ключами из настроек. ' +
              'Они сохранятся в этом браузере. Какой не задан — оставьте пустым.</p>' +
            '<label class="text-sm text-gray-600 dark:text-gray-400">apikey' +
              '<input type="password" name="api" autocomplete="off" class="' + input + '"></label>' +
            '<label class="text-sm text-gray-600 dark:text-gray-400">devkey' +
              '<input type="password" name="dev" autocomplete="off" class="' + input + '"></label>' +
            '<div class="flex gap-3 justify-end">' +
              '<button type="button" class="px-4 py-2.5 rounded-xl bg-gray-200 dark:bg-gray-700 text-gray-800 dark:text-gray-200 font-medium">Отмена</button>' +
              '<button type="submit" class="px-4 py-2.5 rounded-xl bg-red-600 hover:bg-red-700 text-white font-medium">Продолжить</button>' +
            '</div>' +
          '</form>' +
        '</div>';
      var form = box.querySelector('form');
      form.api.value = readKey('api_key');
      form.dev.value = readKey('dev_key');
      function close(ok) {
        box.remove();
        asking = null;
        resolve(ok);
      }
      form.addEventListener('submit', function (ev) {
        ev.preventDefault();
        saveKey('api_key', form.api.value.trim());
        saveKey('dev_key', form.dev.value.trim());
        close(true);
      });
      form.querySelector('button[type="button"]').addEventListener('click', function () { close(false); });
      box.addEventListener('keydown', function (ev) { if (ev.key === 'Escape') close(false); });
      document.body.appendChild(box);
      form.api.focus();
    });
    return asking;
  }

  function request(url, opts) {
    return fetch(url, withKeys(opts)).then(function (r) {
      if (r.status === 403) throw new Error('этот раздел открыт только из локальной сети');
      if (r.status !== 401) return r;
      return askKeys().then(function (ok) {
        if (!ok) throw new Error('нужен ключ');
        return request(url, opts);
      });
    });
  }

  function init() {
    renderHeader();
    apply(isDark());
    fillStatus();
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', init);
  } else {
    init();
  }

  window.App = { fetch: request, saveKey: saveKey };
})();
