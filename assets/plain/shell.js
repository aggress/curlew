// Curlew's built-in look: the top bar's light/dark button.
(function () {
  var root = document.documentElement, btn = document.querySelector('[data-house-theme-toggle]');
  if (!btn) return;
  function sync() {
    btn.setAttribute('aria-label', root.getAttribute('data-theme') === 'dark' ? 'Switch to light theme' : 'Switch to dark theme');
  }
  btn.addEventListener('click', function () {
    var next = root.getAttribute('data-theme') === 'dark' ? 'light' : 'dark';
    root.setAttribute('data-theme', next);
    try { window.localStorage.setItem('curlew-theme', next); } catch (e) {}
    sync();
  });
  sync();
})();
