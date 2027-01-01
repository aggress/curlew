/* Curlew client: theme, and the entity page's SVG charts and 24 h scrub
   track over the series embedded in the page (D11). It renders the same
   marks as src/chart.rs; colours are CSS classes, so a theme needs no
   re-render. */
(function () {
'use strict';

/* ---------- a phone's search row opens from the top bar ---------- */
var sBtn = document.querySelector('.searchbtn');
var sRow = document.getElementById('askrow');
if (sBtn && sRow) {
  var sInput = document.getElementById('askInput');
  var setSearch = function (open) {
    sRow.classList.toggle('open', open);
    sBtn.setAttribute('aria-expanded', open ? 'true' : 'false');
    if (open) sInput.focus(); else sBtn.focus();
  };
  sBtn.addEventListener('click', function () { setSearch(!sRow.classList.contains('open')); });
  sInput.addEventListener('keydown', function (e) {
    if (e.key === 'Escape' && sRow.classList.contains('open') && getComputedStyle(sBtn).display !== 'none') setSearch(false);
  });
}

// the app menu and the light/dark toggle are the theme kit's (kit.js) or the built-in look's (shell.js).
if (window.themeReady) window.themeReady();

// post a notification link's #token, or say it didn't ack.
var ackf = document.getElementById('ackf');
if (ackf) {
  var tok = /^#token=([0-9a-f]{32})$/.exec(location.hash);
  history.replaceState(null, '', location.pathname);
  if (tok) { ackf.token.value = tok[1]; ackf.submit(); } else location.replace(ackf.dataset.fail);
}

/* ---------- helpers ---------- */
// clocks are in Curlew's zone (<html data-tz>), as the server's are, not the viewer's.
var TZ = document.documentElement.getAttribute('data-tz') || undefined;
var ZONED = new Intl.DateTimeFormat('en-GB', { timeZone: TZ, hourCycle: 'h23', year: 'numeric',
  month: 'numeric', day: 'numeric', hour: '2-digit', minute: '2-digit', second: '2-digit' });
function zp(ms) {
  var o = {};
  ZONED.formatToParts(new Date(ms)).forEach(function (p) { o[p.type] = p.value; });
  return o;
}
// The zone's calendar day of ms, as a UTC midnight in ms (so days subtract).
function zday(ms) { var p = zp(ms); return Date.UTC(+p.year, p.month - 1, +p.day); }
function fmtClock(ts) {
  var hm = hhmmZ(ts);
  var days = Math.round((zday(Date.now()) - zday(ts * 1000)) / 86400000);
  if (days <= 0) return hm;
  if (days <= 1) return 'yesterday ' + hm;
  return new Date(ts * 1000).toLocaleDateString('en-GB', { timeZone: TZ, month: 'short', day: 'numeric' }) + ' ' + hm;
}
function hhmmZ(ts) {
  return new Date(ts * 1000).toLocaleTimeString('en-GB',
    { timeZone: TZ, hour: '2-digit', minute: '2-digit', timeZoneName: 'short' });
}
function hhmm(ts) {
  var p = zp(ts * 1000);
  return p.hour + ':' + p.minute;
}
function esc(s) {
  return String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;')
    .replace(/>/g, '&gt;').replace(/"/g, '&quot;').replace(/'/g, '&apos;');
}

/* ---------- the phone's bottom bar: header links ----------
   Feed, the rail's sections and the entity pane. A tap shows its pane and
   scrolls the rail to the section. Desktop hides the bar and shows both
   panes; the header's section links scroll the rail. */
var tabs = document.getElementById('tabs');
if (tabs) {
  var rail = document.getElementById('rail');
  var stageEl = document.querySelector('main .stage');
  function reducedMotion() {
    return !!(window.matchMedia && matchMedia('(prefers-reduced-motion: reduce)').matches);
  }
  function scrollToSection(id) {
    var el = document.getElementById(id);
    if (el) el.scrollIntoView({ block: 'start', behavior: reducedMotion() ? 'auto' : 'smooth' });
  }
  function showTab(t) {
    rail.classList.toggle('show', t === 'feed');
    stageEl.classList.toggle('hide', t === 'feed');
  }
  function activate(b) {
    tabs.querySelectorAll('button').forEach(function (x) {
      x.classList.toggle('on', x === b);
      if (x === b) x.setAttribute('aria-current', 'true'); else x.removeAttribute('aria-current');
    });
  }
  tabs.querySelectorAll('button').forEach(function (b) {
    b.addEventListener('click', function () {
      if (b.hasAttribute('data-goto')) {
        showTab('feed');
        activate(b);
        scrollToSection(b.getAttribute('data-goto'));
      } else {
        var t = b.getAttribute('data-tab');
        showTab(t);
        activate(b);
        if (t === 'feed') scrollToSection('sec-events');
      }
    });
  });
  var def = tabs.getAttribute('data-default') || 'feed';
  showTab(def);
  var init = tabs.querySelector('button[data-tab="' + def + '"]');
  if (init) activate(init);
}

/* ---------- header search (DESIGN §6) ----------
   Filters the feed as you type; a panel match jumps to its chart; Enter
   opens an entity by name or unique prefix. Esc clears, "/" focuses. */
var ask = document.getElementById('askInput');
// the entity page's cursor setter; the question box uses it.
var setCursorHook = null;
// "14:35" (latest past, local) or "-2h"/"-30m"/"-1d" -> unix s or null.
function timeToken(s) {
  var m = /^(\d{1,2}):(\d{2})$/.exec(s);
  var now = Date.now() / 1000;
  if (m) {
    // That wall time today in Curlew's zone: guess it as UTC, then take off the zone's offset there.
    var guess = (zday(now * 1000) + (parseInt(m[1], 10) * 60 + parseInt(m[2], 10)) * 60000) / 1000;
    var g = zp(guess * 1000);
    var t = guess - (Date.UTC(+g.year, g.month - 1, +g.day, +g.hour, +g.minute) / 1000 - guess);
    if (parseInt(m[1], 10) > 23 || parseInt(m[2], 10) > 59) return null;
    return t > now ? t - 86400 : t;
  }
  m = /^-(\d+)\s*(m|h|d)$/.exec(s);
  if (m) return now - parseInt(m[1], 10) * { m: 60, h: 3600, d: 86400 }[m[2]];
  return null;
}
// "+ N more" opens folded rows; delegated and kept across feed swaps.
var feedExpanded = false;
function unfoldFeed() {
  Array.prototype.forEach.call(document.querySelectorAll('#sec-events [data-fold]:not(.acked)'), function (el) {
    el.removeAttribute('data-fold');
    el.hidden = false;
  });
  var m = document.querySelector('[data-more]');
  if (m) m.parentNode.removeChild(m);
}
// the acknowledged line toggles its rows, kept across feed swaps.
var ackedOpen = false;
function showAcked() {
  var b = document.querySelector('#sec-events [data-acked]');
  if (b) b.setAttribute('aria-expanded', String(ackedOpen));
  Array.prototype.forEach.call(document.querySelectorAll('#sec-events .item.acked'), function (el) {
    if (ackedOpen) el.removeAttribute('data-fold'); else el.setAttribute('data-fold', '');
    el.hidden = !ackedOpen;
  });
}
document.addEventListener('click', function (ev) {
  if (!ev.target.closest) return;
  if (ev.target.closest('[data-acked]')) {
    ackedOpen = !ackedOpen;
    showAcked();
    return;
  }
  if (!ev.target.closest('[data-more]')) return;
  feedExpanded = true;
  unfoldFeed();
});
if (ask) {
  function norm(s) { return (s || '').toLowerCase(); }
  // Read at each search: the feed section is swapped as the cursor moves.
  function feedItemsNow() {
    return Array.prototype.slice.call(
      document.querySelectorAll('#rail .item:not(.ent), .fleetcard .item'));
  }
  var entNames = Array.prototype.slice.call(document.querySelectorAll('#rail a.item.ent'))
    .map(function (a) { return decodeURIComponent(a.getAttribute('href').replace('/entity/', '')); });
  var slots = Array.prototype.slice.call(document.querySelectorAll('.chart-slot'))
    .map(function (s) {
      var card = s.closest ? s.closest('.card') : null;
      var h = card ? card.querySelector('h2') : null;
      return { card: card, hay: norm((h ? h.textContent : '') + ' ' + s.getAttribute('data-panel')) };
    }).filter(function (x) { return x.card; });
  function applyAsk() {
    var q2 = norm(ask.value).replace(/\s+/g, ' ').trim();
    if (timeToken(q2) !== null) q2 = '';  // a time is not a text filter
    // a search looks through folded rows too.
    var feedItems = feedItemsNow();
    feedItems.forEach(function (el) {
      if (el.hasAttribute('data-fold')) el.hidden = !q2;
    });
    // The folds are open while searching: "+ N more" would be stale.
    Array.prototype.forEach.call(document.querySelectorAll('[data-more], [data-acked]'), function (b) {
      b.hidden = !!q2;
    });
    feedItems.forEach(function (el) {
      el.classList.toggle('hide', !!q2 && el.textContent.toLowerCase().indexOf(q2) === -1);
    });
    var hit = null;
    if (q2) {
      for (var i = 0; i < slots.length; i++) {
        if (slots[i].hay.indexOf(q2) !== -1) { hit = slots[i].card; break; }
      }
    }
    slots.forEach(function (x) { x.card.classList.remove('hit'); });
    if (hit) {
      hit.classList.add('hit');
      hit.scrollIntoView({ block: 'center' });
    }
  }
  ask.addEventListener('input', applyAsk);
  ask.addEventListener('keydown', function (ev) {
    if (ev.key === 'Escape') { ask.value = ''; applyAsk(); ask.blur(); return; }
    if (ev.key !== 'Enter') return;
    ev.preventDefault();
    var q2 = norm(ask.value).replace(/\s+/g, ' ').trim();
    if (!q2) return;
    var tt = timeToken(q2);
    if (tt !== null) {
      if (setCursorHook) setCursorHook(tt);
      return;
    }
    var exact = [], pref = [];
    entNames.forEach(function (n) {
      var l = n.toLowerCase();
      if (l === q2) exact.push(n);
      else if (l.indexOf(q2) === 0) pref.push(n);
    });
    // Open on a unique match only: one exact name, else one prefix.
    var target = exact.length === 1 ? exact[0]
      : (!exact.length && pref.length === 1 ? pref[0] : null);
    if (target) window.location.href = '/entity/' + encodeURIComponent(target);
  });
  document.addEventListener('keydown', function (ev) {
    if (ev.key !== '/') return;
    var tag = (document.activeElement && document.activeElement.tagName) || '';
    if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return;
    ev.preventDefault();
    var sb = document.querySelector('.searchbtn');
    if (sb && sb.getAttribute('aria-expanded') === 'false' && getComputedStyle(sb).display !== 'none') sb.click();
    else ask.focus();
  });
}

/* ---------- entity pages: SVG charts + scrub track ---------- */
var blob = document.getElementById('entity-data');
var trackEl = document.getElementById('track');
if (!blob || !trackEl) return;

var data = JSON.parse(blob.textContent);
var panels = (data.panels || []).filter(function (p) { return p.points && p.points.length > 1; });
if (!panels.length) {
  var sc = document.querySelector('.scrub');
  if (sc) sc.style.display = 'none';
  return;
}

var primary = panels[0];
var T0 = primary.points[0][0];
var T1 = primary.points[primary.points.length - 1][0];
// The cursor lives in ?at= (unix s) for deep links and back/forward. A fixed ~6 h span, no zoom.
var q = new URLSearchParams(window.location.search);
var WIN_MIN = 360;
var at0 = parseInt(q.get('at'), 10);
var CUR = isFinite(at0)
  ? Math.min(T1, Math.max(T0 + WIN_MIN * 60, at0))
  : T1;                         // scrub cursor (unix s)
// live is the server's now; a past ?at= holds until a scrub.
var NOW = data.now || T1;
var PIN = at0 < NOW - 300 ? at0 : null;
function pAt() { return PIN !== null ? PIN : CUR; }
function atM() { return PIN !== null ? PIN : CUR >= T1 ? NOW : CUR; }
// the yesterday ghost, on unless ?c=0.
var COMPARE = q.get('c') !== '0';
var charts = [];

/* ---------- the chart: same mark table as src/chart.rs (D11) ---------- */
function fmtAxis(v, unit) {
  if (unit === 'ms' && v >= 1000) return (v / 1000).toFixed(1) + ' s';
  var s = Math.abs(v) >= 100 ? v.toFixed(0) : v.toFixed(1);
  return unit ? s + ' ' + unit : s;
}
// As src/chart.rs y_range: sizes and counts from zero; gauges fit data and threshold.
function yRange(dmin, dmax, thr, unit) {
  var lo = dmin, hi = dmax;
  if (thr != null) { lo = Math.min(lo, thr); hi = Math.max(hi, thr); }
  if (!isFinite(lo) || !isFinite(hi)) return [0, 1];
  if (['', 'B', 'KB', 'MB', 'GB', 'TB', 'min'].indexOf(unit || '') >= 0) return [0, Math.max(1, Math.max(hi, 0) * 1.1)];
  var minSpan = Math.max(Math.abs(hi) * 0.05, 1), span = hi - lo;
  if (span < minSpan) { var ex = (minSpan - span) / 2; lo -= ex; hi += ex; }
  var pad = (hi - lo) * 0.1, lo2 = lo - pad;
  if (dmin >= 0 && lo2 < 0) lo2 = 0;
  return [lo2, hi + pad + (lo2 - (lo - pad))];
}
// The root text size over 16 px: labels sized in rem grow with the phone's text size, and the space drawn
// for them grows with it.
function remScale() { return parseFloat(getComputedStyle(document.documentElement).fontSize) / 16 || 1; }

// `w`: the slot's CSS px width; drawn at it, 12 px labels stay 12 px on a phone (owner, 1 Oct). The plot keeps its
// height at any text size; the label band below it grows (.chart-slot .chart's height matches H).
function chartSvg(p, a, b, cur, w) {
  var REM = remScale(), W = Math.max(280, Math.round(w || 600)), pr = 8, pt = 8, pb = Math.round(18 * REM), H = 102 + pb,
      GLYPH = 7.3 * REM;
  var pts = [];
  p.points.forEach(function (pt2) {
    if (isFinite(pt2[1]) && pt2[0] >= a && pt2[0] <= b) pts.push(pt2);
  });
  if (!pts.length || b <= a) return '';
  // a lines panel's per-label series (absent otherwise).
  var lines = (p.lines || []).filter(function (l) { return l.points && l.points.length; });
  var hasLines = lines.length > 0;
  // a lines panel scales to its lines, never the sum (as src/chart.rs).
  var dmax = -Infinity, dmin = Infinity;
  (hasLines ? lines : [{ points: pts }]).forEach(function (l) {
    l.points.forEach(function (pt2) {
      if (!isFinite(pt2[1]) || pt2[0] < a || pt2[0] > b) return;
      if (pt2[1] > dmax) dmax = pt2[1];
      if (pt2[1] < dmin) dmin = pt2[1];
    });
  });
  var thr = p.threshold != null && isFinite(p.threshold) ? p.threshold : null;
  var rg = yRange(dmin, dmax, thr, p.unit), lo = rg[0], hi = rg[1];
  var zb = ['', 'B', 'KB', 'MB', 'GB', 'TB', 'min'].indexOf(p.unit || '') >= 0;
  var labMax = fmtAxis(zb ? hi / 1.1 : hi, p.unit), labMin = fmtAxis(lo, p.unit);
  // y labels inside the plot over a halo (same rule as src/chart.rs).
  var pl = 8;
  var x = function (t) { return pl + ((t - a) / Math.max(1, b - a)) * (W - pl - pr); };
  var y = function (v) { return pt + (1 - (v - lo) / (hi - lo)) * (H - pt - pb); };

  var line = '';
  for (var i = 0; i < pts.length; i++) {
    line += (i === 0 ? 'M' : 'L') + x(pts[i][0]).toFixed(1) + ',' + y(pts[i][1]).toFixed(1) + ' ';
  }
  var area = line + 'L' + x(b).toFixed(1) + ',' + y(lo).toFixed(1) +
             ' L' + x(a).toFixed(1) + ',' + y(lo).toFixed(1) + ' Z';

  var g = '';
  var showMax = true, showMin = true;
  if (thr != null && thr >= lo && thr <= hi) {
    var ty = y(thr);
    // Numbered, at the left, clear of the live cursor (same as src/chart.rs).
    var olab = (p.threshold_label || 'objective') + ' ' + fmtAxis(thr, p.unit);
    var oy = ty - 3 < pt + 12 ? ty + 13 : ty - 3;
    showMax = Math.abs(oy - (pt + 12)) >= 14;
    showMin = Math.abs(oy - (H - pb - 4)) >= 14;
    g += '<line class="obj" x1="' + pl + '" x2="' + (W - pr) + '" y1="' + ty.toFixed(1) + '" y2="' + ty.toFixed(1) + '"/>';
    g += '<text class="objlab" x="' + (pl + 4) + '" y="' + oy.toFixed(1) + '">' + esc(olab) + '</text>';
  }
  // labels at the tick's foot; of two that touch the later stays (as src/chart.rs).
  var dlabs = '', placed = [];
  var free = function (l, r) {
    return !placed.some(function (o) { return l < o[1] + 6 && r + 6 > o[0]; });
  };
  (p.deploys || []).filter(function (d) { return isFinite(d[0]) && d[0] >= a && d[0] <= b; })
    .sort(function (d1, d2) { return d2[0] - d1[0]; })
    .forEach(function (d) {
      var dx = x(d[0]);
      g += '<line class="deploy" x1="' + dx.toFixed(1) + '" x2="' + dx.toFixed(1) + '" y1="' + pt + '" y2="' + (H - pb) +
           '"><title>' + esc(d[1]) + ' · ' + hhmmZ(d[0]) + '</title></line>';
      var tw = GLYPH * String(d[1] || '').length;
      var right = dx + 3 + tw > W - pr;  // near the right edge, label to the left
      var lx = right ? dx - 3 : dx + 3, l = right ? lx - tw : lx, r = right ? lx : lx + tw;
      if (!free(l, r)) return;
      placed.push([l, r]);
      dlabs += '<text class="deplab" x="' + lx.toFixed(1) + '" y="' + (H - 3) + '" text-anchor="' +
               (right ? 'end' : 'start') + '">' + esc(d[1]) + '</text>';
    });
  // The ghost is the sum's history: not drawn over per-label lines.
  if (COMPARE && !hasLines && p.ghost && p.ghost.length > 1) {
    // Ghost samples carry yesterday's times, drawn a day forward (as src/chart.rs).
    var DAY = 86400;
    var gl = '';
    var started2 = false;
    p.ghost.forEach(function (pt2) {
      var t = pt2[0] + DAY;
      if (!isFinite(pt2[1]) || t < a || t > b) return;
      gl += (started2 ? 'L' : 'M') + x(t).toFixed(1) + ',' + y(pt2[1]).toFixed(1) + ' ';
      started2 = true;
    });
    if (gl) g += '<path class="gline" d="' + gl + '"/>';
  }
  if (lines.length) {
    // top-N labels in --accent shades 1.0..0.35, "other" ghost (as src/chart.rs).
    var n = lines.filter(function (l) { return l.label !== 'other'; }).length;
    var k = 0;
    lines.forEach(function (l) {
      var ld = '';
      var started3 = false;
      l.points.forEach(function (pt2) {
        if (!isFinite(pt2[1]) || pt2[0] < a || pt2[0] > b) return;
        ld += (started3 ? 'L' : 'M') + x(pt2[0]).toFixed(1) + ',' + y(pt2[1]).toFixed(1) + ' ';
        started3 = true;
      });
      if (!ld) return;
      if (l.label === 'other') {
        g += '<path class="lother" data-label="' + esc(l.label) + '" data-op="1" d="' + ld + '"/>';
      } else {
        var op = n === 1 ? 1 : Math.max(0.35, Math.round((1 - 0.65 * k / (n - 1)) * 100) / 100);
        g += '<path class="lline" data-label="' + esc(l.label) + '" data-op="' + op.toFixed(2) +
             '" stroke-opacity="' + op.toFixed(2) + '" d="' + ld + '"/>';
        k++;
      }
    });
  } else {
    g += '<path class="area" d="' + area + '"/>';
    g += '<path class="line" d="' + line + '"/>';
  }

  // A lines panel dots the cursor line only; cv feeds the accessible name.
  var cc = Math.min(b, Math.max(a, cur));
  var cx = x(cc);
  var cv = pts[0][1];
  for (var k = pts.length - 1; k >= 0; k--) {
    if (pts[k][0] <= cc) { cv = pts[k][1]; break; }
  }
  g += '<line class="cursor" x1="' + cx.toFixed(1) + '" x2="' + cx.toFixed(1) + '" y1="' + pt + '" y2="' + (H - pb) + '"/>';
  if (!hasLines) {
    g += '<circle class="curdot" cx="' + cx.toFixed(1) + '" cy="' + y(cv).toFixed(1) + '" r="3.5"/>';
  }

  function ylab(y, lab) {
    g += '<rect class="ylbg" x="' + (pl + 2) + '" y="' + (y - 10 * REM).toFixed(1) + '" width="' + (lab.length * GLYPH + 4).toFixed(1) +
      '" height="' + (13 * REM).toFixed(1) + '"/><text class="ax yl" x="' + (pl + 4) + '" y="' + y + '">' + esc(lab) + '</text>';
  }
  if (showMax) ylab(pt + Math.round(12 * REM), labMax);
  if (showMin) ylab(H - pb - 4, labMin);
  if (free(x(a), x(a) + GLYPH * 5)) g += '<text class="ax" x="' + x(a).toFixed(1) + '" y="' + (H - 3) + '">' + hhmm(a) + '</text>';
  if (free(x(b) - GLYPH * 5, x(b))) g += '<text class="ax" x="' + x(b).toFixed(1) + '" y="' + (H - 3) + '" text-anchor="end">' + hhmm(b) + '</text>';
  g += dlabs;

  var tone = p.tone === 'bad' ? ' tone-bad' : p.tone === 'warn' ? ' tone-warn' : p.tone === 'good' ? ' tone-good' : '';
  // the chart's range and padding map pointer x to time. Name as src/web.rs.
  var nowV = isFinite(p.current) ? p.current : cv;
  var alab = esc((p.title || '') + ' chart, ' + hhmmZ(a) + ' to ' + hhmmZ(b) +
                 ', now ' + fmtAxis(nowV, p.unit));
  return '<svg class="chart' + tone + '" viewBox="0 0 ' + W + ' ' + H + '" role="img" aria-label="' + alab + '"' +
         ' data-from="' + a + '" data-to="' + b + '"' +
         ' data-pl="' + (pl / W) + '" data-pr="' + (pr / W) + '">' + g + '</svg>';
}

panels.forEach(function (p) {
  var slot = document.querySelector('.chart-slot[data-panel="' + CSS.escape(p.id) + '"]');
  if (!slot) return;
  charts.push({ p: p, slot: slot, sel: null });
  // scrub on track or chart. Handlers on the slot (survives re-renders); the
  // mapping is frozen at pointerdown, since the chart re-renders under the drag.
  var drag = null;
  function chartTime(ev) {
    var f = ((ev.clientX - drag.r.left) / drag.r.width - drag.pl) /
            Math.max(1e-6, 1 - drag.pl - drag.pr);
    f = Math.min(1, Math.max(0, f));
    return drag.from + f * (drag.to - drag.from);
  }
  slot.addEventListener('pointerdown', function (ev) {
    var svg = slot.querySelector('svg.chart');
    var from = svg && svg.getAttribute('data-from');
    if (!from) {
      // First paint is the server's SVG: draw the client one, then read its mapping.
      renderCharts();
      svg = slot.querySelector('svg.chart');
      from = svg && svg.getAttribute('data-from');
      if (!from) return; // no data in this window: nothing to map
    }
    drag = {
      from: parseFloat(from),
      to: parseFloat(svg.getAttribute('data-to')),
      pl: parseFloat(svg.getAttribute('data-pl')),
      pr: parseFloat(svg.getAttribute('data-pr')),
      r: svg.getBoundingClientRect()
    };
    slot.setPointerCapture(ev.pointerId);
    setCur(chartTime(ev)); // a tap without a drag jumps
  });
  slot.addEventListener('pointermove', function (ev) {
    if (!drag) return;
    setCur(chartTime(ev));
  });
  ['pointerup', 'pointercancel'].forEach(function (n) {
    slot.addEventListener(n, function () { drag = null; });
  });
});

/* a lines panel's legend — tap an item to take that line to full
   opacity and dim the rest; tap it again to restore. The state survives
   re-renders (scrub, compare toggle) via charts[].sel. */
charts.forEach(function (c) {
  var legend = c.slot.parentNode.querySelector('.legend');
  if (!legend) return;
  legend.querySelectorAll('.lg.lvl').forEach(function (it) {
    it.style.setProperty('--sh', it.getAttribute('data-shade'));
    it.addEventListener('click', function () {
      c.sel = c.sel === it.getAttribute('data-label') ? null : it.getAttribute('data-label');
      applyHi(c);
    });
  });
});
function applyHi(c) {
  var svg = c.slot.querySelector('svg.chart');
  if (!svg) return;
  svg.querySelectorAll('path.lline, path.lother').forEach(function (pth) {
    if (c.sel) {
      pth.style.strokeOpacity = pth.getAttribute('data-label') === c.sel ? 1 : 0.2;
    } else {
      pth.style.strokeOpacity = '';  // fall back to the path's own shade
    }
  });
  var legend = c.slot.parentNode.querySelector('.legend');
  if (legend) legend.querySelectorAll('.lg.lvl').forEach(function (it) {
    it.classList.toggle('on', it.getAttribute('data-label') === c.sel);
    it.setAttribute('aria-pressed', it.getAttribute('data-label') === c.sel ? 'true' : 'false');
  });
}
// the legend shows each line's value at the cursor.
function legendVals(c) {
  if (!(c.p.lines && c.p.lines.length)) return;
  var legend = c.slot.parentNode.querySelector('.legend');
  legend.querySelectorAll('.lg.lvl').forEach(function (it) {
    var lv = it.querySelector('.lv');
    if (!lv) return;
    var l = null;
    for (var i = 0; i < c.p.lines.length; i++) {
      if (c.p.lines[i].label === it.getAttribute('data-label')) { l = c.p.lines[i]; break; }
    }
    if (!l) return;
    var v = null;
    for (var j = l.points.length - 1; j >= 0; j--) {
      if (l.points[j][0] <= CUR && isFinite(l.points[j][1])) { v = l.points[j][1]; break; }
    }
    lv.textContent = v == null ? '' : fmtAxis(v, c.p.unit);
  });
}

/* ---------- the track: 24 h overview + window thumb ---------- */
var trackSvg = trackSvgEl();
function trackSvgEl() { return document.getElementById('trackSvg'); }

function renderTrack() {
  var W = Math.max(320, trackEl.clientWidth || 1000);
  var H = trackEl.clientHeight || 44; // 32 px on a phone, both taller by the labels' growth at a larger text size
  trackSvg.setAttribute('viewBox', '0 0 ' + W + ' ' + H);
  var x = function (t) { return ((t - T0) / (T1 - T0)) * W; };
  var s = '';

  // 24 h of firing intervals (page --bad, warn --warn, acked --ghost) as a
  // 4 px strip on the base line, a stop at each end, HH:MM labels above.
  var REM = remScale(), TOP = Math.round(14 * REM);
  (data.alerts || []).forEach(function (iv) {
    if (iv[1] < T0 || iv[0] > T1 + 600) return;
    // An alert that began at the live edge still shows, as a sliver.
    var x0 = Math.max(0, Math.min(x(iv[0]), W - 3)), x1 = Math.max(x0 + 3, Math.min(W, x(iv[1])));
    s += '<rect class="fire ' + (iv[2] === 'page' || iv[2] === 'acked' ? iv[2] : 'warn') + '" x="' + x0.toFixed(1) +
         '" y="' + (H - 5) + '" width="' + Math.max(1.5, x1 - x0).toFixed(1) + '" height="4"/>';
  });
  s += '<line class="base" x1="0" x2="' + W + '" y1="' + (H - 0.5) + '" y2="' + (H - 0.5) + '"/>';
  s += '<line class="stop" x1="1" x2="1" y1="' + (TOP + 4) + '" y2="' + H + '"/>' +
       '<line class="stop now" x1="' + (W - 1.5) + '" x2="' + (W - 1.5) + '" y1="' + TOP + '" y2="' + H + '"/>';

  // deploy ticks: --warn verticals with a small marker on top
  (primary.deploys || []).forEach(function (d) {
    var dx = x(d[0]);
    if (dx < 0 || dx > W) return;
    s += '<line class="deploy" x1="' + dx.toFixed(1) + '" x2="' + dx.toFixed(1) + '" y1="' + TOP + '" y2="' + H + '"/>';
    s += '<circle class="deploydot" cx="' + dx.toFixed(1) + '" cy="' + (TOP + 2) + '" r="2.5">' +
         '<title>' + esc(d[1] || 'deploy') + ' · ' + esc(fmtClock(d[0])) + '</title></circle>';
  });

  // window thumb
  var winSecs = WIN_MIN * 60;
  var xl = x(Math.max(T0, CUR - winSecs));
  s += '<rect class="thumbfill" x="' + xl.toFixed(1) + '" y="' + TOP + '" width="' + Math.max(0, x(CUR) - xl).toFixed(1) + '" height="' + (H - TOP) + '"/>';
  s += '<line class="thumb" x1="' + x(CUR).toFixed(1) + '" x2="' + x(CUR).toFixed(1) + '" y1="' + TOP + '" y2="' + H + '"/>';

  // Whole-hour labels, at most one per ~72 px.
  var maxLabels = Math.max(2, Math.floor(W / 72));
  var hours = Math.max(1, Math.ceil((T1 - T0) / 3600 / maxLabels));
  var lstep = hours * 3600;
  for (var t = Math.ceil(T0 / lstep) * lstep; t <= T1; t += lstep) {
    var lx = x(t);
    if (lx < 16 || lx > W - 16) continue;
    s += '<text class="tl" x="' + lx.toFixed(1) + '" y="' + Math.round(10 * REM) + '" text-anchor="middle">' + hhmm(t) + '</text>';
  }
  trackSvg.innerHTML = s;

  var live = atM() >= NOW - 300;
  var label = document.getElementById('scrubNow');
  if (label) label.innerHTML = fmtClock(pAt()) + (live ? '<span class="live">· live</span>' : '');
  // the track is a slider to a screen reader.
  trackEl.setAttribute('aria-valuemin', T0); trackEl.setAttribute('aria-valuemax', T1);
  trackEl.setAttribute('aria-valuenow', Math.round(CUR));
  trackEl.setAttribute('aria-valuetext', fmtClock(pAt()) + (live ? ', live' : ''));
}

// Card value and stat follow the cursor, formatted and toned as src/web.rs fmt_val.
function fmtVal(v, unit) {
  if (v == null || !isFinite(v)) return '\u2014';
  var a = Math.abs(v);
  var s = a >= 100 ? v.toFixed(0) : a >= 10 ? v.toFixed(1) : v.toFixed(2);
  return unit ? s + ' ' + unit : s;
}
function toneFor(p, v) {
  if (v == null || !isFinite(v)) return '';
  var over = function (b) { return p.lower_is_better ? v > b : v < b; };
  if (p.bad_at != null && over(p.bad_at)) return 'bad';
  if (p.warn_at != null && over(p.warn_at)) return 'warn';
  return '';
}
function valueAt(p, t) {
  var v = null;
  for (var i = 0; i < p.points.length; i++) {
    if (p.points[i][0] > t) break;
    if (isFinite(p.points[i][1])) v = p.points[i][1];
  }
  return v;
}
var statEls = [].slice.call(document.querySelectorAll('.sumcard .stat > div'));
function cursorValues(c) {
  // At the live edge the server's instant read stands.
  var live = CUR >= T1 - 1;
  var v = live && isFinite(c.p.current) ? c.p.current : valueAt(c.p, CUR);
  if (v == null) return;
  var txt = fmtVal(v, c.p.unit), tone = live ? (c.p.tone || '') : toneFor(c.p, v);
  var el = c.slot.parentNode.querySelector('h2 .hv .v');
  if (el) { el.textContent = txt; el.className = 'v' + (tone ? ' ' + tone : ''); }
  statEls.forEach(function (d) {
    var k = d.querySelector('.k'), n = d.querySelector('.n');
    if (k && n && k.textContent === c.p.title) { n.textContent = txt; n.className = 'n' + (tone ? ' ' + tone : ''); }
  });
}
function renderCharts() {
  var a = Math.max(T0, CUR - WIN_MIN * 60);
  charts.forEach(function (c) {
    c.slot.innerHTML = chartSvg(c.p, a, CUR, CUR, c.slot.clientWidth);
    cursorValues(c);
    applyHi(c);    // keep the legend highlight across re-renders
    legendVals(c); // legend values follow the cursor
  });
}

// Charts are drawn at their slot's width: redraw after a resize/rotate.
var resizeT = null;
window.addEventListener('resize', function () {
  clearTimeout(resizeT);
  resizeT = setTimeout(function () { if (charts.length) renderCharts(); }, 150);
});

function setCur(t) {
  CUR = Math.min(T1, Math.max(T0 + WIN_MIN * 60, t));
  PIN = null;
  render();
}
setCursorHook = setCur;
// replaceState: scrubbing mustn't flood history. &l= and &w= only when not default.
function syncUrl() {
  try {
    // no ?at= at the live edge, so a later reload is live.
    var s = window.location.pathname + '?' + (PIN === null && CUR >= T1 ? '' : 'at=' + Math.round(atM()) + '&') + 'c=' + (COMPARE ? 1 : 0);
    if (LAYER && LAYER !== 'overview') s += '&l=' + LAYER;
    if (LOG_WIN && LOG_WIN !== 15) s += '&w=' + LOG_WIN;
    history.replaceState(null, '', s + logParams());
  } catch (e) {}
}

/* compare toggle: shows/hides the previous-day dashed series */
var cmpBtn = document.querySelector('.scrub .win button[data-compare]');
if (cmpBtn) {
  cmpBtn.classList.toggle('on', COMPARE);
  cmpBtn.setAttribute('aria-pressed', String(COMPARE));
  cmpBtn.addEventListener('click', function () {
    COMPARE = !COMPARE;
    cmpBtn.classList.toggle('on', COMPARE);
    cmpBtn.setAttribute('aria-pressed', String(COMPARE));
    render();
  });
}

// once a scrub settles (400 ms) the feed is refetched at the cursor and swapped.
var feedTimer = null, feedSeq = 0, feedWant = null;
// When the feed on the page was composed (data-at: unix s or "live").
var feedSec0 = document.getElementById('sec-events');
var feedKey = (feedSec0 && feedSec0.getAttribute('data-at')) || 'live';
function fetchFeed() {
  var key = atM() >= NOW - 300 ? 'live' : String(Math.round(atM()));
  // Back on the shown moment: drop any fetch still in flight for another.
  if (key === feedKey) { feedSeq++; feedWant = null; return; }
  if (key === feedWant) return;
  feedWant = key;
  var n = ++feedSeq;
  fetch('/feed' + (key === 'live' ? '' : '?at=' + key))
    .then(function (r) { return r.ok ? r.text() : null; })
    .then(function (html) {
      if (n !== feedSeq) return;
      feedWant = null;
      var cur = document.getElementById('sec-events');
      if (!html || !cur) return;
      var tmp = document.createElement('div');
      tmp.innerHTML = html;
      var next = tmp.querySelector('#sec-events');
      if (!next) return;
      cur.parentNode.replaceChild(next, cur);
      feedKey = key;  // only after a successful swap
      if (feedExpanded) unfoldFeed();
      showAcked();
      var a = document.getElementById('askInput');
      if (a && a.value) a.dispatchEvent(new Event('input'));
    })
    .catch(function () { if (n === feedSeq) feedWant = null; });
}

function render() {
  renderCharts(); renderTrack(); syncUrl();
  if (feedTimer) clearTimeout(feedTimer);
  feedTimer = setTimeout(fetchFeed, 400);
  // logs refetch once a scrub settles (400 ms): one request per drag.
  if (panes.logs && !panes.logs.hidden) {
    if (logTimer) clearTimeout(logTimer);
    logTimer = setTimeout(fetchLogs, 400);
  }
}

/* drag to travel */
var dragging = false;
function posToTime(ev) {
  var r = trackEl.getBoundingClientRect();
  // the last 12 px are live; a finger rarely lands on the end.
  if (r.right - ev.clientX <= 12) return T1;
  var fx = Math.min(1, Math.max(0, (ev.clientX - r.left) / r.width));
  return T0 + fx * (T1 - T0);
}
trackEl.addEventListener('pointerdown', function (ev) {
  dragging = true;
  trackEl.setPointerCapture(ev.pointerId);
  setCur(posToTime(ev));
});
trackEl.addEventListener('pointermove', function (ev) {
  if (!dragging) return;
  setCur(posToTime(ev));
});
['pointerup', 'pointercancel'].forEach(function (n) {
  trackEl.addEventListener(n, function () { dragging = false; });
});
// tap (not drag) jumps
trackEl.addEventListener('click', function (ev) {
  if (dragging) return;
  setCur(posToTime(ev));
});

// Arrows step a twelfth of the window, End is now; not in form controls.
document.addEventListener('keydown', function (ev) {
  if (ev.key !== 'ArrowLeft' && ev.key !== 'ArrowRight' && ev.key !== 'End') return;
  var tag = (document.activeElement && document.activeElement.tagName) || '';
  if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return;
  if (document.activeElement.getAttribute('role') === 'tab') return;  // the layer tabs use ← → themselves
  var step = (WIN_MIN * 60) / 12;
  if (ev.key === 'ArrowLeft') setCur(CUR - step);
  else if (ev.key === 'ArrowRight') setCur(CUR + step);
  else setCur(T1);
  ev.preventDefault();
});

var hint = document.getElementById('scrubHint');
// the span is a fixed 6 h — the hint says so, not "1h–24h".
if (hint && window.innerWidth >= 900) hint.textContent = 'drag or use ← → to travel · charts show the 6 h before the cursor';

/* ---------- layers + the logs pane (DESIGN §3/§5) ----------
   Overview / Logs / Services tab strip; the 15 m / 1 h / 6 h window
   toggle scopes the logs only — the charts keep their fixed 6 h span
   (WIN_MIN). Log text is UNTRUSTED: everything goes through esc(). */
var layersNav = document.getElementById('layers');
var LAYER = 'overview';
var LOG_WIN = parseInt(q.get('w'), 10);
if (LOG_WIN !== 15 && LOG_WIN !== 60 && LOG_WIN !== 360) LOG_WIN = 15;
// the search box's text and level, in the URL.
var LOG_Q = (q.get('q') || '').trim();
var LOG_LEVEL = /^(error|warn|info)$/.test(q.get('level')) ? q.get('level') : '';
function logParams() { return (LOG_Q ? '&q=' + encodeURIComponent(LOG_Q) : '') + (LOG_LEVEL ? '&level=' + LOG_LEVEL : ''); }
var panes = {};
document.querySelectorAll('section[data-pane]').forEach(function (s) {
  panes[s.getAttribute('data-pane')] = s;
});
function showLayer(l) {
  if (!panes[l]) l = 'overview';
  LAYER = l;
  Object.keys(panes).forEach(function (k) { panes[k].hidden = k !== l; });
  if (layersNav) {
    layersNav.querySelectorAll('button[data-layer]').forEach(function (b) {
      var on = b.getAttribute('data-layer') === l;
      b.classList.toggle('on', on);
      b.setAttribute('aria-selected', on ? 'true' : 'false');
      b.tabIndex = on ? 0 : -1;
    });
  }
}
function winWord(w) { return w === 15 ? '15 min' : w === 60 ? '1 h' : '6 h'; }
function hhmmss(ms) {
  var p = zp(ms);
  return p.hour + ':' + p.minute + ':' + p.second;
}
var logsSeq = 0;
var logTimer = null;
function filtered() { return !!(LOG_Q || LOG_LEVEL); }
function hl(s) {
  var n = LOG_Q.toLowerCase(), low = s.toLowerCase(), out = '', i = 0, k;
  while (n && (k = low.indexOf(n, i)) >= 0) out += esc(s.slice(i, k)) + '<mark>' + esc(s.slice(k, i = k + n.length)) + '</mark>';
  return out + esc(s.slice(i));
}
function renderSearch(j, err) {
  var sum = document.getElementById('logSum');
  document.getElementById('logClear').hidden = !filtered();
  sum.className = err ? 'bad' : '';
  sum.textContent = err ? 'Couldn’t search: the logs store didn’t answer (' + err + ').' : j.summary || '';
  sum.hidden = !sum.textContent;
}
function renderLogs(j) {
  var pat = document.getElementById('patterns');
  var lines = document.getElementById('logLines');
  var title = document.getElementById('patTitle');
  var count = document.getElementById('patCount');
  var f = filtered();
  renderSearch(j);
  lineCount(f ? j.matched : '');
  if (title) title.textContent = 'Patterns in the ' + winWord(LOG_WIN) + ' before ' + hhmmZ(pAt());
  if (count) count.textContent = f ? (j.patterns || []).length + ' of ' + j.patterns_total
    : (j.total || 0) + ' lines' + (j.truncated ? ' · first 2000' : '');
  var ps = j.patterns || [];
  // a pattern absent before the latest deploy reads "new since v1.2.3".
  var dep = j.deploy || null;
  pat.innerHTML = ps.length ? ps.map(function (p) {
    var cls = 'n' + (p.level === 'error' ? ' bad' : p.level === 'warn' ? ' warn' : '');
    // a known pattern reads "known (ISSUE 42)", --bad only when it jumped.
    var d = p.known
      ? '<span class="d' + (p.jumped ? ' up' : '') + '" title="' + esc(p.known.reason) + '">' +
        esc(p.known.label) + (p.jumped ? ', jumped' : '') + '</span>'
      : p.new_since_deploy
      ? '<span class="d up">new since ' + esc((dep && dep.version) || 'deploy') + '</span>'
      : '<span class="d">' + esc(p.level) + '</span>';
    return '<div class="pattern"><span class="' + cls + '">' + p.n + '</span><span class="m">' +
      hl(p.template) + '</span>' + d + '</div>';
  }).join('') : '<div class="empty">' + (f ? 'No pattern matches.' : 'No log lines in this window.') + '</div>';
  var ls = j.lines || [];
  lines.innerHTML = ls.length ? ls.map(function (l) {
    return '<div class="row"><span class="t">' + hhmmss(l.t) + '</span><span class="lv ' + esc(l.level) +
      '">' + esc(l.level) + '</span><span class="msg">' + hl(l.msg) + '</span></div>';
  }).join('') : '<div class="empty">' + esc(j.none || 'Nothing here.') + '</div>';
  // the tab badge: the window's error count
  var badge = layersNav && !f ? layersNav.querySelector('button[data-layer="logs"] .tbadge') : null;
  if (badge) {
    var errs = 0;
    ps.forEach(function (p) { if (p.level === 'error') errs += p.n; });
    badge.textContent = String(errs);
    badge.hidden = !(errs > 0);
  }
}
function renderLogsError(msg) {
  var pat = document.getElementById('patterns');
  var lines = document.getElementById('logLines');
  renderSearch(null, msg);
  lineCount('unknown');
  if (pat) pat.innerHTML = '<div class="empty">The logs backend did not answer (' + esc(msg) + ').</div>';
  if (lines) lines.innerHTML = '<div class="empty">The logs store didn’t answer; the lines are unknown.</div>';
}
function lineCount(v) {
  var c = document.getElementById('lineCount');
  c.textContent = v;
  c.className = v === 'unknown' ? 'v bad' : 'v';
}
function fetchLogs() {
  var pane = panes.logs;
  if (!pane) return;
  var n = ++logsSeq;
  fetch('/api/entities/' + encodeURIComponent(pane.getAttribute('data-entity')) +
    '/logs?at=' + Math.round(pAt()) + '&win=' + LOG_WIN + logParams())
    .then(function (r) {
      return r.json().then(function (j) { j._status = r.status; return j; },
        function () { return { _status: r.status, error: 'the request failed' }; });
    })
    .then(function (j) {
      if (n !== logsSeq) return;  // a newer request is on its way
      if (j.configured === false) {  // no logs backend: drop the layer
        var lb = layersNav ? layersNav.querySelector('button[data-layer="logs"]') : null;
        if (lb) lb.hidden = true;
        pane.hidden = true;
        if (LAYER === 'logs') showLayer('overview');
        return;
      }
      if (j.error) { renderLogsError(j.error); return; }
      renderLogs(j);
    })
    .catch(function () { if (n === logsSeq) renderLogsError('the request failed'); });
}
// "logs →" acts as the Logs tab, keeping cursor and window.
var logsLink = document.querySelector('.logslink[data-goto-layer="logs"]');
if (logsLink && panes.logs) {
  logsLink.addEventListener('click', function (ev) {
    ev.preventDefault();
    showLayer('logs');
    syncUrl();
    fetchLogs();
  });
}
var layer0 = q.get('l');
showLayer(layer0 && panes[layer0] ? layer0 : 'overview');
if (layersNav) {
  layersNav.querySelectorAll('button[data-layer]').forEach(function (b) {
    b.addEventListener('click', function () {
      var l = b.getAttribute('data-layer');
      if (!panes[l]) return;
      showLayer(l);
      syncUrl();
      if (l === 'logs') fetchLogs();
    });
  });
  // ARIA tabs: arrows, Home and End move between them.
  layersNav.addEventListener('keydown', function (ev) {
    var tabs = Array.prototype.slice.call(layersNav.querySelectorAll('[role="tab"]'));
    var i = tabs.indexOf(document.activeElement), n = tabs.length;
    var j = { ArrowLeft: i - 1, ArrowRight: i + 1, Home: 0, End: n - 1 }[ev.key];
    if (i < 0 || j === undefined) return;
    ev.preventDefault();
    tabs[(j + n) % n].focus();
    tabs[(j + n) % n].click();
  });
}
var winBtns = Array.prototype.slice.call(document.querySelectorAll('.scrub .win button[data-w]'));
winBtns.forEach(function (b) {
  b.classList.toggle('on', parseInt(b.getAttribute('data-w'), 10) === LOG_WIN);
  b.setAttribute('aria-pressed', String(parseInt(b.getAttribute('data-w'), 10) === LOG_WIN));
  b.addEventListener('click', function () {
    var w = parseInt(b.getAttribute('data-w'), 10);
    if (w !== 15 && w !== 60 && w !== 360) return;
    LOG_WIN = w;
    winBtns.forEach(function (x) { x.classList.toggle('on', x === b); x.setAttribute('aria-pressed', String(x === b)); });
    syncUrl();
    if (panes.logs && !panes.logs.hidden) fetchLogs();
  });
});
var logForm = document.getElementById('logSearch');
if (logForm && panes.logs) {
  var logQ = document.getElementById('logQ'), qTimer;
  var lvBtns = logForm.querySelectorAll('button[data-level]');
  var press = function () {
    lvBtns.forEach(function (b) {
      var on = b.getAttribute('data-level') === LOG_LEVEL;
      b.classList.toggle('on', on);
      b.setAttribute('aria-pressed', String(on));
    });
  };
  var search = function (level) {
    clearTimeout(qTimer);
    var v = logQ.value.trim();
    if (level !== undefined) LOG_LEVEL = level;
    else if (v === LOG_Q) return;
    LOG_Q = v;
    press();
    syncUrl();
    fetchLogs();
  };
  logQ.value = LOG_Q;
  press();
  lvBtns.forEach(function (b) {
    b.addEventListener('click', function () { search(b.getAttribute('data-level')); });
  });
  logQ.addEventListener('input', function () { clearTimeout(qTimer); qTimer = setTimeout(search, 300); });
  logForm.addEventListener('submit', function (ev) { ev.preventDefault(); search(); });
  document.getElementById('logClear').addEventListener('click', function (ev) {
    ev.preventDefault();
    logQ.value = '';
    search('');
    logQ.focus();
  });
}
// No logs fetch on load (DESIGN §7: 1 HTML + 1 series JSON); the error badge fills once logs open.

render();
})();

/* ---------- add, remove, hide metrics ----------
   "+ Add a metric" opens a sheet; a card's ⋯ menu removes, hides or moves
   it. Each action reloads the page with a 10 s Undo toast. */
(function () {
function post(url, body) {
  return fetch(url, {
    method: 'POST',
    headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
    body: body || ''
  }).then(function (r) { return r.text().then(function (t) { var j; try { j = JSON.parse(t); } catch (e) { j = { error: t }; } j._status = r.status; return j; }); });
}
function enc(o) {
  return Object.keys(o).map(function (k) { return encodeURIComponent(k) + '=' + encodeURIComponent(o[k]); }).join('&');
}
function esc(s) {
  return String(s == null ? '' : s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
}
// Keep the toast and undo across the reload; let the poller wake first.
function done(label, undo) {
  try { sessionStorage.setItem('curlew-toast', JSON.stringify({ label: label, undo: undo || null, at: Date.now() })); } catch (e) {}
  setTimeout(function () { window.location.reload(); }, 1200);
}
var toast = document.getElementById('toast');
// a refused write says why (e.g. "… only at <sign-in url>"), with no Undo.
function failed(j) {
  if (!toast) return;
  document.getElementById('toastText').textContent = j.error || 'That did not work.';
  document.getElementById('toastUndo').hidden = true;
  toast.hidden = false;
  say(j.error || 'That did not work.');
  clearTimeout(failed.t);
  failed.t = setTimeout(function () { toast.hidden = true; }, 15000);
}
// The page's live region: what a toast or a reloaded item shows is also read out.
function say(text) { var r = document.getElementById('say'); if (r) { r.textContent = ''; setTimeout(function () { r.textContent = text; }, 50); } }
if (toast) {
  var t = null;
  try { t = JSON.parse(sessionStorage.getItem('curlew-toast') || 'null'); sessionStorage.removeItem('curlew-toast'); } catch (e) {}
  if (t && Date.now() - t.at < 15000) {
    document.getElementById('toastText').textContent = t.label;
    var undoBtn = document.getElementById('toastUndo');
    undoBtn.hidden = !t.undo;
    undoBtn.onclick = function () {
      toast.hidden = true;
      post(t.undo.url, t.undo.body).then(function (j) { if (j._status !== 200) failed(j); else done('Undone', null); });
    };
    toast.hidden = false;
    say(t.label);
    setTimeout(function () { toast.hidden = true; }, 10000);
  }
}

// After Acknowledge or Undo reload with the tapped item at the same height (owner, 11 Nov).
function scroller(el) {
  for (var p = el && el.parentElement; p; p = p.parentElement) {
    if (/auto|scroll/.test(getComputedStyle(p).overflowY)) return p;
  }
  return document.scrollingElement;
}
try {
  var at = JSON.parse(sessionStorage.getItem('curlew-at') || 'null');
  sessionStorage.removeItem('curlew-at');
  if (at && at.path === location.pathname && Date.now() - at.t < 15000) {
    var back = document.querySelector('[data-alert="' + CSS.escape(at.key) + '"]');
    if (back) {
      scroller(back).scrollTop += back.getBoundingClientRect().top - at.top;
      var line = back.querySelector('.acked-line');
      say((line ? line.textContent : 'Acknowledgement undone') + ': ' + back.querySelector('.t').textContent);
    }
  }
} catch (e) {}

// Acknowledge and Undo answer with no toast; Silence keeps the 10 s Undo toast.
document.querySelectorAll('form[action$="/ack"], form[action$="/unack"], form[action="/silences"]').forEach(function (f) {
  f.addEventListener('submit', function (ev) {
    ev.preventDefault();
    var ack = /\/(un)?ack$/.test(f.getAttribute('action'));
    var item = f.closest('.item');
    var what = item && item.querySelector('.t') ? item.querySelector('.t').textContent.trim() : '';
    var btn = f.querySelector('button[type="submit"]');
    var was = btn.textContent;
    // the tapped button says what it is doing until the reload.
    btn.disabled = true;
    btn.textContent = !ack ? 'Silencing…' : /unack$/.test(f.getAttribute('action')) ? 'Undoing…' : 'Acknowledging…';
    fetch(f.getAttribute('action'), {
      method: 'POST',
      headers: { 'Content-Type': 'application/x-www-form-urlencoded', 'Accept': ack ? 'text/html' : 'application/json' },
      body: new URLSearchParams(new FormData(f)).toString()
    }).then(function (r) {
      if (!r.ok) return r.text().then(function (t) { btn.disabled = false; btn.textContent = was; failed({ error: t }); });
      if (ack) {
        try {
          sessionStorage.setItem('curlew-at', JSON.stringify({ path: location.pathname, key: item.getAttribute('data-alert'), top: item.getBoundingClientRect().top, t: Date.now() }));
        } catch (e) {}
        return setTimeout(function () { window.location.reload(); }, 1200);
      }
      return r.json().then(function (j) {
        var label = item ? what + ': silenced for 4 h' : was.trim().replace(/^Silence /, 'Silenced ');
        done(label, { url: '/silences/' + j.id + '/remove', body: '' });
      });
    }).catch(function () { btn.disabled = false; btn.textContent = was; failed({}); });
  });
});
// the New silence button says how far it reaches.
var sf = document.querySelector('.silence-form form');
if (sf) {
  var go = sf.querySelector('button[type="submit"]');
  var name = function (n) { return sf.querySelector('select[name="' + n + '"]'); };
  var label = function () {
    var r = name('rule_id').value, e = name('entity').value, d = name('duration');
    var dur = d.options[d.selectedIndex].text;
    go.textContent = 'Silence ' + (r && e ? r + ' on ' + e : r ? r + ' everywhere' : e ? e : 'every alert') + ' for ' + dur;
  };
  // Replacing button text on comment blur cancels the pending click in WebKit.
  sf.querySelectorAll('select').forEach(function (select) { select.addEventListener('change', label); });
  label();
}

var add = document.getElementById('addMetric');
var sheet = document.getElementById('picker');
if (!add || !sheet) return;
var entity = add.getAttribute('data-entity');
var kind = add.getAttribute('data-kind');
var list = document.getElementById('pickerList');
var search = document.getElementById('pickerSearch');
var preview = document.getElementById('pickerPreview');
var data = null;

function spark(points) {
  var W = 300, H = 48, pts = points.filter(function (p) { return isFinite(p[1]); });
  if (pts.length < 2) return '<p class="m">No data in the last 6 h.</p>';
  var t0 = pts[0][0], t1 = pts[pts.length - 1][0], lo = Infinity, hi = -Infinity;
  pts.forEach(function (p) { lo = Math.min(lo, p[1]); hi = Math.max(hi, p[1]); });
  if (hi === lo) { hi += 1; lo -= 1; }
  var d = pts.map(function (p, i) {
    return (i ? 'L' : 'M') + ((p[0] - t0) / Math.max(1, t1 - t0) * W).toFixed(1) + ',' + (H - 4 - (p[1] - lo) / (hi - lo) * (H - 8)).toFixed(1);
  }).join(' ');
  return '<svg class="chart pick-spark" viewBox="0 0 ' + W + ' ' + H + '" preserveAspectRatio="none"><path class="line" d="' + d + '"/></svg>';
}
function fmt(v, unit) {
  if (!isFinite(v)) return '—';
  var s = Math.abs(v) >= 100 ? v.toFixed(0) : Math.abs(v) >= 10 ? v.toFixed(1) : v.toFixed(2);
  return unit && unit !== '/s' ? s + ' ' + unit : (unit === '/s' ? s + ' /s' : s);
}
function row(item, isSuggest) {
  var attr = isSuggest ? 'data-suggest="' + esc(item.key) + '"' : 'data-metric="' + esc(item.name) + '"';
  var sub = isSuggest ? (item.help || '') : item.name + (item.help ? ' — ' + item.help : '');
  var hay = (item.title + ' ' + (item.name || '') + ' ' + (item.help || '')).toLowerCase();
  return '<button type="button" class="pick-row' + (item.pinned ? ' pinned' : '') + '" ' + attr + ' data-hay="' + esc(hay) + '">' +
    '<span class="t">' + esc(item.title) + (item.unit ? ' <span class="m">(' + esc(item.unit) + ')</span>' : '') + (item.pinned ? ' <span class="m">· added</span>' : '') + '</span>' +
    '<span class="s">' + esc(sub) + '</span></button>';
}
function render() {
  var h = '';
  if (data.suggested.length) {
    h += '<h3 class="pick-h">Suggested</h3>' + data.suggested.map(function (s) { return row(s, true); }).join('');
  }
  h += '<h3 class="pick-h">Everything ' + esc(entity) + ' exports <span class="m">(' + data.total + ' metrics)</span></h3>';
  h += data.families.map(function (f) {
    return '<details class="pick-fam"><summary>' + esc(f.family) + ' <span class="m">' + f.count + '</span></summary>' +
      f.metrics.map(function (m) { return row(m, false); }).join('') + '</details>';
  }).join('');
  list.innerHTML = h;
  document.getElementById('pickerBudget').textContent =
    'This pass: ' + data.queries + ' of ' + data.cap + ' queries. Each chart added costs one per ' + (kind === 'host' ? 'host' : 'service') + '.';
}
function filter() {
  var q = search.value.toLowerCase().trim();
  list.querySelectorAll('.pick-row').forEach(function (b) {
    b.hidden = !!q && b.getAttribute('data-hay').indexOf(q) === -1;
  });
  list.querySelectorAll('details.pick-fam').forEach(function (d) {
    var any = d.querySelector('.pick-row:not([hidden])');
    d.hidden = !!q && !any;
    if (q && any) d.open = true;
  });
}
// Outside .app, so the page behind can be made inert while the sheet is open.
var app = document.querySelector('.app');
document.body.appendChild(sheet);
function open() {
  sheet.hidden = false;
  app.inert = true;
  document.body.classList.add('sheet-open');
  search.focus();
  if (data) return;
  fetch('/api/entities/' + encodeURIComponent(entity) + '/metrics').then(function (r) { return r.json(); }).then(function (j) {
    data = j; render(); filter();
  }).catch(function () { list.innerHTML = '<p class="m">Could not read the metrics list from the backend.</p>'; });
}
function close() {
  sheet.hidden = true;
  preview.hidden = true;
  app.inert = false;
  document.body.classList.remove('sheet-open');
  add.focus();
}
add.addEventListener('click', open);
document.getElementById('pickerClose').addEventListener('click', close);
sheet.addEventListener('click', function (ev) { if (ev.target === sheet) close(); });
document.addEventListener('keydown', function (ev) { if (ev.key === 'Escape' && !sheet.hidden) close(); });
search.addEventListener('input', filter);

list.addEventListener('click', function (ev) {
  var b = ev.target.closest ? ev.target.closest('.pick-row') : null;
  if (!b) return;
  var pick = b.hasAttribute('data-suggest') ? { suggest: b.getAttribute('data-suggest') } : { metric: b.getAttribute('data-metric') };
  preview.hidden = false;
  preview.innerHTML = '<p class="m">Loading a 6 h preview…</p>';
  preview.scrollIntoView({ block: 'nearest' });
  fetch('/api/entities/' + encodeURIComponent(entity) + '/preview?' + enc(pick)).then(function (r) { return r.json(); }).then(function (p) {
    var last = p.points.length ? p.points[p.points.length - 1][1] : NaN;
    var kindAll = kind === 'host' ? 'All hosts' : 'All services';
    preview.innerHTML =
      '<div class="pick-ph"><b>' + esc(p.title) + '</b><span class="v">' + esc(fmt(last, p.unit)) + '</span></div>' +
      spark(p.points) +
      '<details class="pick-q"><summary>The query</summary><code>' + esc(p.expr) + '</code></details>' +
      '<div class="pick-scope" role="radiogroup" aria-label="Show it on">' +
      '<label><input type="radio" name="scope" value="kind" checked> ' + kindAll + '</label>' +
      '<label><input type="radio" name="scope" value="entity"> Only ' + esc(entity) + '</label></div>' +
      '<button type="button" class="btn" id="pickAdd">Add</button>';
    document.getElementById('pickAdd').onclick = function () {
      var scope = preview.querySelector('input[name=scope]:checked').value;
      var body = Object.assign({ entity: entity, scope: scope }, pick);
      post('/api/pins', enc(body)).then(function (j) {
        if (j._status !== 200) {
          preview.insertAdjacentHTML('beforeend', '<p class="m warnline">' + esc(j.error || 'Could not add it.') + '</p>');
          return;
        }
        close();
        done('Added ' + j.title + ' to ' + j.scope, { url: '/api/pins/' + j.id + '/remove', body: '' });
      });
    };
  }).catch(function () { preview.innerHTML = '<p class="m">Could not preview this metric.</p>'; });
});

// ⋯ on every card: remove / hide / move, each with Undo.
var menu = null;
function closeMenu(back) {
  if (!menu) return;
  var b = menu.parentNode.querySelector('.cardmenu');
  b.setAttribute('aria-expanded', 'false');
  menu.remove(); menu = null;
  if (back) b.focus();
}
document.addEventListener('click', function (ev) {
  var b = ev.target.closest ? ev.target.closest('.cardmenu') : null;
  if (!b) { if (menu && !(ev.target.closest && ev.target.closest('.menu'))) closeMenu(); return; }
  ev.stopPropagation();
  closeMenu();
  var id = b.getAttribute('data-panel'), title = b.getAttribute('data-title');
  var pin = id.indexOf('pin.') === 0 ? id.slice(4) : null;
  var items = pin
    ? [['Remove', '/api/pins/' + pin + '/remove', '', 'Removed ' + title, '/api/pins/' + pin + '/restore', ''],
       ['Move up', '/api/pins/' + pin + '/up', '', 'Moved ' + title + ' up', '/api/pins/' + pin + '/down', ''],
       ['Move down', '/api/pins/' + pin + '/down', '', 'Moved ' + title + ' down', '/api/pins/' + pin + '/up', '']]
    : [['Hide on all ' + kind + 's', '/api/panels/' + id + '/hide', '', 'Hid ' + title + ' on all ' + kind + 's', '/api/panels/' + id + '/show', ''],
       ['Hide on ' + entity, '/api/panels/' + id + '/hide', enc({ entity: entity }), 'Hid ' + title + ' on ' + entity, '/api/panels/' + id + '/show', enc({ entity: entity })]];
  menu = document.createElement('div');
  menu.className = 'menu';
  b.setAttribute('aria-expanded', 'true');
  items.forEach(function (it) {
    var x = document.createElement('button');
    x.type = 'button';
    x.textContent = it[0];
    x.onclick = function () {
      closeMenu();
      post(it[1], it[2]).then(function (j) {
        if (j._status !== 200) { failed(j); return; }
        done(it[3], { url: it[4], body: it[5] });
      });
    };
    menu.appendChild(x);
  });
  b.parentNode.appendChild(menu);
  menu.querySelector('button').focus();
});
document.addEventListener('keydown', function (ev) { if (ev.key === 'Escape') closeMenu(true); });
})();

/* the Catalog page's buttons. */
(function () {
function post(url, body) {
  return fetch(url, { method: 'POST', headers: { 'Content-Type': 'application/x-www-form-urlencoded' }, body: body || '' });
}
document.querySelectorAll('[data-unpin]').forEach(function (b) {
  b.onclick = function () { post('/api/pins/' + b.getAttribute('data-unpin') + '/remove').then(function () { window.location.reload(); }); };
});
document.querySelectorAll('[data-show]').forEach(function (b) {
  b.onclick = function () {
    var id = b.getAttribute('data-show');
    var ents = (b.getAttribute('data-entities') || '').split(',');
    Promise.all(ents.map(function (e) { return post('/api/panels/' + id + '/show', 'entity=' + encodeURIComponent(e)); }))
      .then(function () { window.location.reload(); });
  };
});
var copy = document.getElementById('copyToml');
if (copy) copy.onclick = function () {
  var t = document.getElementById('tomlText').textContent;
  if (navigator.clipboard) navigator.clipboard.writeText(t).then(function () { copy.textContent = 'Copied'; });
};

// Reload a live page after 5 min untouched in view or 1 min after return; never typing or at ?at=.
var quietSince = Date.now();
['pointerdown', 'keydown', 'wheel', 'touchstart'].forEach(function (e) {
  document.addEventListener(e, function () { quietSince = Date.now(); }, { passive: true });
});
function reloadIfLive(age) {
  if (document.hidden || Date.now() - quietSince < age) return;
  if (new URLSearchParams(location.search).has('at')) return;
  if (document.body.classList.contains('sheet-open')) return;
  if (document.activeElement && /^(INPUT|SELECT|TEXTAREA)$/.test(document.activeElement.tagName)) return;
  if ([].some.call(document.querySelectorAll('input[type=text], input[type=search]'), function (i) { return i.value; })) return;
  location.reload();
}
document.addEventListener('visibilitychange', function () { reloadIfLive(60e3); });
setInterval(function () { reloadIfLive(300e3); }, 30e3);
})();
