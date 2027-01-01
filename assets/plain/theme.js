// Curlew's built-in look: light or dark before paint, from ?theme=, the saved choice, else the system.
(function () {
  var q = new URLSearchParams(window.location.search).get('theme'), s = null;
  try { s = window.localStorage.getItem('curlew-theme'); } catch (e) {}
  var dark = q ? q === 'dark' : s ? s === 'dark' : window.matchMedia('(prefers-color-scheme: dark)').matches;
  document.documentElement.setAttribute('data-theme', dark ? 'dark' : 'light');
})();
