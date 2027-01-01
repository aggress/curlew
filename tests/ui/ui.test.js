/* Curlew UI tests — headless $BROWSER (chromium, the default, firefox or
 * webkit) at mobile (390x844) and desktop (1440x900). Requires a running curlew (APP_PORT, default 19080) in
 * front of the fake Prometheus (FAKE_PORT, default 19095); see run.sh.
 *
 * The suite drives the real alert lifecycle: hot temp band -> firing ->
 * ack -> cold band -> resolved, in each viewport, plus panel/track/
 * silence/theme/API checks. */
'use strict';

const pw = require('playwright-core');

const ENGINE = process.env.BROWSER || 'chromium';
if (!['chromium', 'firefox', 'webkit'].includes(ENGINE)) throw new Error(`BROWSER=${ENGINE}: not chromium, firefox or webkit`);

const APP = `http://127.0.0.1:${process.env.APP_PORT || 19080}`;
const FAKE = `http://127.0.0.1:${process.env.FAKE_PORT || 19095}`;
const PUSH = `http://127.0.0.1:${process.env.PUSH_PORT || 19096}`;
const SHOTS = `${__dirname}/screenshots/${ENGINE}`;

let passed = 0;
let failed = 0;
const failures = [];

function check(name, cond, detail = '') {
  if (cond) {
    passed++;
    console.log(`  ok   ${name}`);
  } else {
    failed++;
    failures.push(`${name}${detail ? ` — ${detail}` : ''}`);
    console.log(`  FAIL ${name}${detail ? ` — ${detail}` : ''}`);
  }
}

async function snapshot() {
  const r = await fetch(`${APP}/api/snapshot`);
  if (!r.ok) throw new Error(`snapshot ${r.status}`);
  return r.json();
}

async function setTemp(high) {
  const r = await fetch(`${FAKE}/fake/temp?high=${high ? 1 : 0}`);
  if (!r.ok) throw new Error(`fake temp ${r.status}`);
}

async function pollUntil(fn, timeoutMs, label) {
  const t0 = Date.now();
  for (;;) {
    let v = false;
    try { v = await fn(); } catch (e) { /* keep polling on transient errors */ }
    if (v) return;
    if (Date.now() - t0 > timeoutMs) throw new Error(`timeout waiting for ${label}`);
    await new Promise((r) => setTimeout(r, 1000));
  }
}

async function alertState() {
  const snap = await snapshot();
  return (snap.alert_states['host.temp.high/web1'] || {}).state || 'absent';
}

async function ensureFiring() {
  await setTemp(true);
  await pollUntil(async () => ['pending', 'firing', 'acked'].includes(await alertState()), 30000, 'alert to leave absent');
  await pollUntil(async () => (await alertState()) === 'firing', 60000, 'alert firing');
}

async function ensureResolved() {
  // Resolved states are not exposed in /api/snapshot (the API only carries
  // active states), so "resolved" means the key is gone from alert_states.
  await setTemp(false);
  await pollUntil(async () => (await alertState()) === 'absent', 60000, 'alert resolved');
  const snap = await snapshot();
  // resolved items collapse to a per-entity count row;
  // a resolved PAGE keeps its own row ("resolved:<entity>:<at>",
  // "fired HH:MM, resolved HH:MM") — the fake's hot-web1 rule is a page.
  const resolvedRow = snap.feed.some((f) => f.entity === 'web1' &&
    f.id.startsWith('resolved:web1:') && /resolved \d\d:\d\d/.test(f.support));
  if (!resolvedRow) throw new Error('alert left active states but no resolved row in feed');
}

// Markup signature of every chart SVG. Charts are static inline SVG
// (D11): a scrub re-renders them (this changes); a theme toggle only
// recolors via CSS variables (this must NOT change).
async function svgSig(page) {
  // Stage charts only — the rail's sparklines are separate anatomy.
  return page.evaluate(() =>
    [...document.querySelectorAll('.stage .chart-slot svg')].map((s) => s.outerHTML)
  );
}

async function collectPageErrors(page, errs) {
  page.on('pageerror', (e) => errs.push(String(e)));
}

/* ---------------- shared page checks ---------------- */

async function checkFleet(page, label) {
  // Home must be a single request: no XHR/fetch for data.
  const dataReqs = [];
  const onReq = (r) => {
    if (r.resourceType() === 'xhr' || r.resourceType() === 'fetch') dataReqs.push(r.url());
  };
  page.on('request', onReq);
  await page.goto(`${APP}/`, { waitUntil: 'domcontentloaded' });
  await page.waitForTimeout(200);
  page.off('request', onReq);
  check(`${label}: home makes no data requests`, dataReqs.length === 0, JSON.stringify(dataReqs));
  check(`${label}: fleet brand`, await page.locator('.brand').innerText().then((t) => t.includes('Curlew')));
  // the word is the fleet worst, not the backend. This runs right
  // after ensureFiring() — the page-severity temp alert is up, so the
  // fleet word is "degraded" even though the backend is healthy
  // ("down" is reserved for a liveness rule — a hot host is not down).
  const sub = await page.locator('.fleetsub').innerText();
  check(`${label}: brand sub shows 1 service · 1 host · degraded (fleet worst)`, sub === '1 service · 1 host · degraded', `got "${sub}"`);
  const ents = await page.locator('.item.ent').count();
  check(`${label}: two entities listed`, ents === 2, `got ${ents}`);
  const entText = await page.locator('.item.ent').allInnerTexts();
  check(`${label}: web1 (host) listed`, entText.some((t) => t.includes('web1') && t.includes('host')), JSON.stringify(entText));
  check(`${label}: scorer (service) listed`, entText.some((t) => t.includes('scorer') && t.includes('service')));
  const stale = await page.locator('.item.ent:has-text("no data")').count();
  check(`${label}: no stale entities`, stale === 0, `got ${stale}`);
  // backend is fresh -> no stale banner
  check(`${label}: no stale banner`, await page.locator('.banner').count() === 0);
  // no canvas anywhere; entity rows carry SVG sparklines
  check(`${label}: no canvas anywhere (D11)`, await page.locator('canvas').count() === 0);
  check(`${label}: sparkline on each entity row`,
    (await page.locator('.item.ent .spark svg').count()) === 2);
  // deploy is a feed event class, narrated as a sentence.
  const deployItem = await page.locator('a.item.info:has-text("web1 deployed v1.2.3")').count();
  check(`${label}: deploy renders as a feed item`, deployItem === 1, `got ${deployItem}`);
  // home = rail (feed + entities) + stage.
  await checkRailStage(page, label, label === 'mobile' ? 'mobile' : 'desktop');
  // with
  // the temp alert firing, the home stage is web1 — the firing entity — with
  // its summary card and the scrubber, as in the demo.
  check(`${label}: home stage is the firing entity`,
    (await page.locator('main .stage h1').innerText().catch(() => '')).startsWith('web1'));
  check(`${label}: home stage carries the summary card`, (await page.locator('.card.sumcard').count()) === 1);
  check(`${label}: scrubber on home`, (await page.locator('.scrub #track').count()) === 1);
  check(`${label}: no all-clear fleet card while an alert fires`, (await page.locator('.card.fleetcard').count()) === 0);
  if (label === 'mobile') {
    check(`${label}: home defaults to the Feed tab`,
      await page.locator('.rail').isVisible() && !(await page.locator('main .stage').isVisible()));
    // the "Entity" tab is now the entity-name
    // button — the pane swap it asserted is unchanged.
    await page.locator('nav.tabs button[data-tab="entity"]').click();
    check(`${label}: entity button swaps to the stage`,
      await page.locator('main .stage').isVisible() && !(await page.locator('.rail').isVisible()));
    check(`${label}: scrubber shows with the charts`, await page.locator('.scrub').isVisible());
    await page.locator('nav.tabs button[data-tab="feed"]').click();
    check(`${label}: Feed button swaps back to the rail`, await page.locator('.rail').isVisible());
    // Nothing on the feed scrubs, so the phone hides the scrubber there.
    check(`${label}: no scrubber on the Feed tab`, !(await page.locator('.scrub').isVisible()));
  }
  // the deep link lands on the entity page showing the same
  // sentence — one source, three surfaces.
  await page.locator('a.item.info:has-text("web1 deployed v1.2.3")').first().click();
  const landing = await page
    .locator('.item.landing:has-text("web1 deployed v1.2.3")')
    .count();
  check(`${label}: deep link landing line renders the same sentence`, landing === 1, `got ${landing}`);
  await page.goto(`${APP}/`, { waitUntil: 'domcontentloaded' });
}

/* rail + stage. Desktop (≥ 900 px) shows both, no tabs; mobile
 * shows exactly one panel at a time, switched by the Feed/Entity tabs. */
async function checkRailStage(page, label, viewport) {
  const tabsVis = await page.locator('nav.tabs').isVisible();
  const railVis = await page.locator('.rail').isVisible();
  const stageVis = await page.locator('main .stage').isVisible();
  if (viewport === 'desktop') {
    check(`${label}: tabs hidden on desktop`, !tabsVis);
    check(`${label}: rail + stage side by side`, railVis && stageVis,
      `rail=${railVis} stage=${stageVis}`);
    const railBox = await page.locator('.rail').boundingBox();
    check(`${label}: rail is 360px`, railBox.width === 360, `got ${railBox.width}`);
    // the top bar's page tabs, Fleet current on home (the rail shows the sections).
    const tabsText = (await page.locator('header.top .navtabs a').allInnerTexts()).map((t) => t.replace(/\s+/g, ' ').trim());
    check(`${label}: header tabs are Fleet, Alerts, Catalog`,
      tabsText.length === 3 && tabsText[0] === 'Fleet' && /^Alerts \d+$/.test(tabsText[1]) && tabsText[2] === 'Catalog',
      JSON.stringify(tabsText));
    check(`${label}: Fleet is the current tab`,
      await page.locator('header.top .navtabs a[aria-current="page"]').innerText() === 'Fleet');
    await page.locator('header.top .navtabs a', { hasText: 'Catalog' }).click();
    await page.waitForURL(/\/catalog$/);
    check(`${label}: Catalog tab opens the catalog`,
      await page.locator('header.top .navtabs a[aria-current="page"]').innerText() === 'Catalog');
    await page.goBack({ waitUntil: 'domcontentloaded' });
  } else {
    check(`${label}: tabs visible on mobile`, tabsVis);
    // A phone's top bar holds no text tabs; Alerts sits under the feed and
    // Catalog under Services, and on their own pages a bottom nav leads back.
    check(`${label}: no text tabs in the phone's top bar`, !(await page.locator('header.top .navtabs').isVisible()));
    check(`${label}: Alerts and Catalog links in the rail on a phone`,
      await page.locator('.phonelink[href="/alerts"]').isVisible() && await page.locator('.phonelink[href="/catalog"]').isVisible());
    const plb = await page.locator('.phonelink[href="/alerts"]').boundingBox();
    check(`${label}: .phonelink is a 44 px target`, !!plb && plb.height >= 44, JSON.stringify(plb));
    await page.locator('.phonelink[href="/alerts"]').click();
    await page.waitForURL(/\/alerts$/);
    check(`${label}: the alerts page's bottom nav marks Alerts and leads to Feed and Catalog`,
      await page.locator('main .pagetabs a[aria-current="page"]').innerText() === 'Alerts'
      && await page.locator('main .pagetabs a[href="/"]').isVisible()
      && await page.locator('main .pagetabs a[href="/catalog"]').isVisible());
    await page.goBack({ waitUntil: 'domcontentloaded' });
    check(`${label}: one panel visible at a time`, railVis !== stageVis,
      `rail=${railVis} stage=${stageVis}`);
    // the tab bar is at the bottom, in thumb reach, with
    // the scrubber directly above it; Feed carries the firing count.
    const vh = page.viewportSize().height;
    const tabs = await page.locator('nav.tabs').boundingBox();
    check(`${label}: tab bar at the bottom of the screen`, Math.abs(tabs.y + tabs.height - vh) <= 1,
      `bottom=${tabs.y + tabs.height} vh=${vh}`);
    const scrub = await page.locator('.scrub').boundingBox().catch(() => null);
    if (scrub) {
      check(`${label}: scrubber sits directly above the tabs`, Math.abs(scrub.y + scrub.height - tabs.y) <= 1,
        `scrub bottom=${scrub.y + scrub.height} tabs top=${tabs.y}`);
    }
    const badge = await page.locator('nav.tabs .tbadge').innerText().catch(() => '');
    const header = await page.locator('.badge-link .count').innerText();
    check(`${label}: Feed tab badge shows the firing count`, badge !== '' && badge === header, `tab=${badge} header=${header}`);
  }
}

/* the header's jump button walks the rail's present sections
 * (Events → Hosts → Services → Jobs, wrapping). The rail's 12 px top
 * padding is why the "at the top" tolerance is 14 px, not 0. */
async function jumpSectionAtTop(page, id) {
  const atTop = (id) => {
    const rail = document.getElementById('rail');
    const s = document.getElementById(id);
    if (!s) return false;
    if (Math.abs(s.getBoundingClientRect().top - rail.getBoundingClientRect().top) <= 14) return true;
    // A late section of a short list cannot reach the top: then the
    // scroller is at its end and the section is in view.
    const sc = rail.scrollHeight > rail.clientHeight + 1 ? rail : document.scrollingElement;
    const atEnd = sc.scrollTop + sc.clientHeight >= sc.scrollHeight - 2;
    const top = s.getBoundingClientRect().top;
    return atEnd && top >= 0 && top < window.innerHeight;
  };
  try {
    await page.waitForFunction(atTop, id, { timeout: 4000 });
    return true;
  } catch (e) {
    return page.evaluate(atTop, id);
  }
}

/* the bottom bar is the rail's section buttons (replacing the old
 * header jump button, whose check this is). A section tap shows the rail
 * and brings that section to the top; Feed returns to Events; the last
 * tapped button carries the active style. */
async function checkBar(page, label) {
  await page.evaluate(() => { document.getElementById('rail').scrollTop = 0; });
  check(`${label}: bar has a button per present section, no jump button`,
    (await page.locator('nav.tabs button[data-goto="sec-hosts"]').count()) === 1
    && (await page.locator('nav.tabs button[data-goto="sec-services"]').count()) === 1
    && (await page.locator('button[data-jump]').count()) === 0);
  const feedOn = async () =>
    ((await page.locator('nav.tabs button[data-tab="feed"]').getAttribute('class')) || '').includes('on');
  await page.locator('nav.tabs button[data-goto="sec-hosts"]').click();
  check(`${label}: Hosts button brings sec-hosts to the top`,
    await jumpSectionAtTop(page, 'sec-hosts'));
  check(`${label}: tapped section button carries the active style`,
    ((await page.locator('nav.tabs button[data-goto="sec-hosts"]').getAttribute('class')) || '').includes('on')
    && !(await feedOn()));
  await page.locator('nav.tabs button[data-goto="sec-services"]').click();
  check(`${label}: Services button brings sec-services to the top`,
    await jumpSectionAtTop(page, 'sec-services'));
  await page.locator('nav.tabs button[data-tab="feed"]').click();
  check(`${label}: Feed returns to sec-events and is active again`,
    (await jumpSectionAtTop(page, 'sec-events')) && (await feedOn()));
}

async function checkBadge(page, label, expectFiring) {
  const badge = page.locator('.badge-link');
  const txt = (await badge.locator('.count').innerText()).trim();
  const words = (await badge.innerText()).replace(/\s+/g, ' ').trim();
  check(`${label}: alert badge names its page`, /^Alerts \d+$/.test(words), `got "${words}"`);
  const aria = await badge.getAttribute('aria-label');
  check(`${label}: alert badge says the count`, aria === (txt === '1' ? '1 alert needs you' : `${txt} alerts need you`), `got "${aria}"`);
  if (expectFiring) {
    check(`${label}: alert badge shows 1`, txt.startsWith('1'), `got "${txt}"`);
    check(`${label}: alert badge hot`, (await badge.getAttribute('class')).includes('hot'));
  } else {
    check(`${label}: alert badge shows 0`, txt.startsWith('0'), `got "${txt}"`);
    check(`${label}: alert badge not hot`, !(await badge.getAttribute('class')).includes('hot'));
  }
}

async function checkEntityPage(page, name, label, expectPanels, linesPanels) {
  // lines panels draw no ghost and no sum cursor dot.
  linesPanels = linesPanels || 0;
  // the entity page is 1 HTML request plus at most one JSON fetch
  // (the range query); data is embedded, not fetched per panel.
  const dataReqs = [];
  const onReq = (r) => {
    if (r.resourceType() === 'xhr' || r.resourceType() === 'fetch') dataReqs.push(r.url());
  };
  // leave the page before first: a refetch the last page had scheduled (400 ms after a scrub) would otherwise fire
  // during the navigation and be counted as this page's
  await page.goto('about:blank');
  page.on('request', onReq);
  await page.goto(`${APP}/entity/${name}`, { waitUntil: 'domcontentloaded' });
  await page.waitForTimeout(200);
  page.off('request', onReq);
  check(`${label}: entity page = 1 HTML + at most 1 JSON data request`,
    dataReqs.length <= 1 && dataReqs.every((u) => u.includes('/api/')),
    JSON.stringify(dataReqs));
  check(`${label}: entity page loads`, await page.locator('h1').innerText().then((t) => t.includes(name)));

  // data blob is valid JSON with the expected panels
  const blob = await page.evaluate(() => {
    const el = document.getElementById('entity-data');
    return el ? JSON.parse(el.textContent) : null;
  });
  check(`${label}: data blob present`, blob !== null && blob.entity === name);
  check(`${label}: data blob has ${expectPanels} panels`, blob && blob.panels.length === expectPanels,
    blob ? `got ${blob.panels.length}` : 'no blob');
  if (blob) {
    const short = blob.panels.filter((p) => (p.points || []).length < 100).map((p) => p.id);
    check(`${label}: every panel has a full series`, short.length === 0, `short: ${short.join(',')}`);
  }

  const slots = await page.locator('.chart-slot').count();
  check(`${label}: ${expectPanels} chart slots`, slots === expectPanels, `got ${slots}`);

  const sigs = await svgSig(page);
  check(`${label}: every chart painted as SVG (D11)`,
    sigs.length === expectPanels && sigs.every((s) => /^<svg class="chart( [a-z-]+)?"/.test(s) && s.includes('</svg>')),
    `got ${sigs.length}`);
  check(`${label}: no canvas on entity page`, await page.locator('canvas').count() === 0);

  // DESIGN §2 mark table: objective line + label, cursor line + dot
  check(`${label}: objective line labelled`, await page.locator('.stage .chart .objlab').count() >= 1);
  check(`${label}: cursor line + dot in every chart`,
    (await page.locator('.stage .chart .cursor').count()) === expectPanels &&
    (await page.locator('.stage .chart .curdot').count()) === expectPanels - linesPanels,
    `cursor=${await page.locator('.stage .chart .cursor').count()} dot=${await page.locator('.stage .chart .curdot').count()}`);
  // on load the cursor sits at the live edge (right of the viewBox)
  const nearEdge = await page.evaluate(() =>
    [...document.querySelectorAll('.stage .chart-slot svg')].map((s) => {
      const x = parseFloat(s.querySelector('.cursor').getAttribute('x1'));
      const w = parseFloat(s.getAttribute('viewBox').split(' ')[2]);
      return x / w;
    }));
  check(`${label}: cursor at live edge`, nearEdge.every((f) => f >= 0.95), JSON.stringify(nearEdge));

  // compare ghost — previous day as a dashed series in the same
  // window, toggle in the scrubber, state remembered in the URL (?c=).
  check(`${label}: ghost series in every non-lines chart`,
    (await page.locator('.stage .chart .gline').count()) === expectPanels - linesPanels,
    `got ${await page.locator('.stage .chart .gline').count()}`);
  check(`${label}: compare on by default`,
    (await page.locator('.scrub .win button[data-compare]').getAttribute('class')).includes('on'));
  await page.locator('.scrub .win button[data-compare]').click();
  check(`${label}: compare off removes the ghost`,
    (await page.locator('.stage .chart .gline').count()) === 0);
  check(`${label}: compare state in the URL`, page.url().includes('c=0'));
  await page.locator('.scrub .win button[data-compare]').click();
  check(`${label}: compare on restores the ghost`,
    (await page.locator('.stage .chart .gline').count()) === expectPanels - linesPanels,
    `got ${await page.locator('.stage .chart .gline').count()}`);

  // the entity page carries the rail too — feed + entities, with the
  // active row marked; mobile defaults to the Entity tab.
  check(`${label}: rail lists the entities`, (await page.locator('.rail .item.ent').count()) >= 2);
  check(`${label}: active entity row marked`,
    (await page.locator(`.rail .item.ent.on`).count()) === 1);
  const tabsVis = await page.locator('nav.tabs').isVisible();
  if (tabsVis) {
    check(`${label}: entity page defaults to the Entity tab`,
      await page.locator('main .stage').isVisible() && !(await page.locator('.rail').isVisible()));
    await page.locator('nav.tabs button[data-tab="feed"]').click();
    check(`${label}: Feed tab shows the rail on the entity page`,
      await page.locator('.rail').isVisible() && !(await page.locator('main .stage').isVisible()));
    await page.locator('nav.tabs button[data-tab="entity"]').click();
  } else {
    check(`${label}: rail + stage side by side`,
      await page.locator('.rail').isVisible() && await page.locator('main .stage').isVisible());
  }

  // scrub track structure
  // the band is the entity's alert history
  // (rect.fire), not the first panel's series (.band/.tline are gone).
  const track = {
    base: await page.locator('#trackSvg .base').count(),
    thumb: await page.locator('#trackSvg .thumbfill').count(),
    cursor: await page.locator('#trackSvg .thumb').count(),
    labels: await page.locator('#trackSvg text.tl').count(),
  };
  check(`${label}: track renders baseline/thumb`, track.base === 1 && track.thumb === 1 && track.cursor === 1, JSON.stringify(track));
  check(`${label}: track has time labels`, track.labels >= 3, `got ${track.labels}`);
  // Labels never touch, at any width (390 px used to overlap).
  const boxes = await page.evaluate(() =>
    [...document.querySelectorAll('#trackSvg text.tl')].map((t) => { const r = t.getBoundingClientRect(); return [r.left, r.right]; }));
  const overlap = boxes.some((b, i) => i > 0 && b[0] < boxes[i - 1][1] + 4);
  check(`${label}: track labels do not overlap`, !overlap, JSON.stringify(boxes));
  check(`${label}: track labels are HH:MM`, (await page.evaluate(() => [...document.querySelectorAll('#trackSvg text.tl')].map((t) => t.textContent))).every((t) => /^\d\d:\d\d$/.test(t)));
  const nowText = await page.locator('#scrubNow').innerText();
  check(`${label}: scrub clock shown`, /\d{2}:\d{2}/.test(nowText), `got "${nowText}"`);
  check(`${label}: scrub at live edge`, await page.locator('#scrubNow .live').count() === 1);

  // the 15 m / 1 h / 6 h window buttons are
  // back — they scope the logs layer only; the charts keep their fixed ~6 h
  // span, asserted below.
  check(`${label}: window buttons scope the logs layer`,
    (await page.locator('.scrub button[data-w]').count()) === 3);
  // a deploy label in the time row can take a time's place, so the
  // span is read from the chart's accessible name ("cpu chart, 03:45 UTC to 09:45 UTC").
  const spanH = await page.evaluate(() => {
    const svg = document.querySelector('.chart-slot svg');
    const t = svg && (svg.getAttribute('aria-label') || '').match(/(\d\d:\d\d) \S+ to (\d\d:\d\d)/);
    if (!t) return -1;
    t.shift();
    const m = (x) => parseInt(x.slice(0, 2), 10) * 60 + parseInt(x.slice(3), 10);
    return ((m(t[1]) - m(t[0]) + 1440) % 1440) / 60;
  });
  check(`${label}: charts span 6 h`, Math.abs(spanH - 6) < 0.1, `span=${spanH} h`);

  // the built-in fonts are served and drawn, not a system fallback.
  const fam = await page.evaluate(() => [getComputedStyle(document.body).fontFamily,
    getComputedStyle(document.querySelector('.legend, .foot')).fontFamily]);
  check(`${label}: type stacks`, fam.map(stack => stack.split(',')[0].replace(/["']/g, '')).join('|') === 'Instrument Sans|JetBrains Mono',
    JSON.stringify(fam));
  await page.evaluate(() => document.fonts.ready);
  if (ENGINE !== 'chromium') {
    // Firefox and WebKit lack CDP. Check the loaded face and its rendered glyph widths.
    for (const [sel, want] of [['h1, .headline, .brand', 'Instrument Sans'], ['.foot', 'JetBrains Mono']]) {
      const drawn = await page.locator(sel).first().evaluate((node, family) => {
        const style = getComputedStyle(node);
        const canvas = document.createElement('canvas').getContext('2d');
        const width = font => {
          canvas.font = style.fontWeight + ' 32px ' + font;
          return canvas.measureText('Curlew MWIl. 01234').width;
        };
        const rendered = width(style.fontFamily);
        return Array.from(document.fonts).some(face =>
          face.family.replace(/["']/g, '') === family && face.status === 'loaded') &&
          rendered === width('"' + family + '", serif') && rendered !== width('serif');
      }, want);
      check(`${label}: ${sel} renders in ${want}`, drawn);
    }
    return;
  }
  const cdp = await page.context().newCDPSession(page);
  await cdp.send('DOM.enable'); await cdp.send('CSS.enable');
  const { root } = await cdp.send('DOM.getDocument');
  for (const [sel, want] of [['h1, .headline, .brand', 'Instrument Sans'], ['.foot', 'JetBrains Mono']]) {
    const { nodeId } = await cdp.send('DOM.querySelector', { nodeId: root.nodeId, selector: sel });
    const { fonts } = nodeId ? await cdp.send('CSS.getPlatformFontsForNode', { nodeId }) : { fonts: [] };
    check(`${label}: ${sel} renders in ${want}`, fonts.length > 0 && fonts.every((f) => f.familyName === want),
      JSON.stringify(fonts.map((f) => f.familyName)));
  }
  await cdp.detach();
}

/* the logs layer — tab strip, window toggle, patterns, badge and
   escaping, end to end against the fake's VictoriaLogs subset.
   ownPattern: a template from the entity's own stream (the host pane is
   host.name:="web1", so it also carries the services' lines from that host —
   ERRORs in the hour are therefore expected on both pages).
   shot: screenshot the logs layer before returning to Overview. */
async function checkLogsLayer(page, name, label, ownPattern, shot) {
  const logsTab = page.locator('#layers button[data-layer="logs"]');
  check(`${label}: ${name} has a Logs layer tab`, (await logsTab.count()) === 1);
  await logsTab.click();
  await page.waitForFunction(() => {
    const p = document.getElementById('patterns');
    return p && !p.textContent.includes('Loading…');
  });
  check(`${label}: logs pane shown, charts hidden`,
    await page.locator('section[data-pane="logs"]').isVisible() &&
    !(await page.locator('section[data-pane="overview"]').isVisible()));
  check(`${label}: logs tab carries the on class`,
    (await logsTab.getAttribute('class')).includes('on'));
  check(`${label}: URL gains l=logs`, new URL(page.url()).searchParams.get('l') === 'logs');
  const clock = (await page.locator('#scrubNow').innerText()).replace(/· live$/, '').trim();
  check(`${label}: pattern title names the window and the cursor`,
    (await page.locator('#patTitle').innerText()) === `Patterns in the 15 min before ${clock}`,
    `got "${await page.locator('#patTitle').innerText()}" clock="${clock}"`);
  check(`${label}: a pattern templates its digits as #`,
    (await page.locator('#patterns .pattern .m:has-text("#")').count()) >= 1);
  check(`${label}: log lines rendered`, (await page.locator('#logLines .row').count()) >= 1);
  // the badge is counted per window; ERRORs come every 23 min, so widen to
  // 1 h before asserting on them
  await page.locator('.scrub .win button[data-w="60"]').click();
  await page.waitForFunction(() =>
    document.getElementById('patTitle').textContent.includes('1 h before'));
  check(`${label}: 1 h window in the title`,
    (await page.locator('#patTitle').innerText()).includes('1 h before'));
  check(`${label}: 1 h window in the URL`, new URL(page.url()).searchParams.get('w') === '60');
  check(`${label}: 1 h button carries the on class`,
    (await page.locator('.scrub .win button[data-w="60"]').getAttribute('class')).includes('on'));
  check(`${label}: the entity's own stream is present`,
    (await page.locator(`#patterns .pattern .m:has-text("${ownPattern}")`).count()) >= 1, ownPattern);
  const badge = logsTab.locator('.tbadge');
  const badgeText = (await badge.innerText()).trim();
  check(`${label}: error badge visible with a count`,
    (await badge.isVisible()) && /^\d+$/.test(badgeText) && parseInt(badgeText, 10) > 0,
    `badge="${badgeText}"`);
  check(`${label}: an error pattern is marked bad`,
    (await page.locator('#patterns .pattern .n.bad').count()) >= 1);
  if (name === 'scorer') {
    const escRow = page.locator('#logLines .row .msg:has-text("<b>bold</b>")');
    check(`${label}: hostile log text reaches the page as text`,
      (await escRow.count()) === 1 && (await escRow.first().innerText()).includes('<b>bold</b>'),
      `got ${await escRow.count()}`);
    check(`${label}: no raw markup inside the log pane`, (await page.locator('#logLines b').count()) === 0);
    // the search box filters, highlights and keeps the filter in the URL.
    await page.locator('#logQ').fill('bold');
    await page.waitForFunction(() => !document.getElementById('logSum').hidden);
    const rows = await page.locator('#logLines .row .msg').allInnerTexts();
    check(`${label}: search keeps only matching lines`,
      rows.length >= 1 && rows.every((m) => m.toLowerCase().includes('bold')), JSON.stringify(rows));
    check(`${label}: the match is marked`, (await page.locator('#logLines mark').count()) >= 1);
    check(`${label}: hostile text stays text under a search`, (await page.locator('#logLines b').count()) === 0);
    check(`${label}: the sentence counts what was searched`,
      /^\d+ of \d+ lines in the 1 h before .* contain “bold”\.$/.test(await page.locator('#logSum').innerText()),
      await page.locator('#logSum').innerText());
    check(`${label}: URL gains q=bold`, new URL(page.url()).searchParams.get('q') === 'bold');
    await page.locator('#logSearch button[data-level="error"]').click();
    await page.waitForFunction(() => document.getElementById('logSum').textContent.includes('at error'));
    check(`${label}: level in the URL and pressed`,
      new URL(page.url()).searchParams.get('level') === 'error' &&
      (await page.locator('#logSearch button[data-level="error"]').getAttribute('aria-pressed')) === 'true');
    if (shot) await page.screenshot({ path: shot.replace('.png', '-search.png'), fullPage: true });
    await page.locator('#logClear').click();
    await page.waitForFunction(() => document.getElementById('logSum').hidden);
    check(`${label}: Clear empties the box, the level and the URL`,
      (await page.locator('#logQ').inputValue()) === '' &&
      new URL(page.url()).searchParams.get('q') === null &&
      new URL(page.url()).searchParams.get('level') === null);
  }
  if (shot) await page.screenshot({ path: shot });
  // back to the state the later checks expect
  await page.locator('.scrub .win button[data-w="15"]').click();
  await page.locator('#layers button[data-layer="overview"]').click();
  check(`${label}: back to overview with 15 m and a clean URL`,
    new URL(page.url()).searchParams.get('l') === null &&
    new URL(page.url()).searchParams.get('w') === null &&
    await page.locator('section[data-pane="overview"]').isVisible());
}

/* the label-dimensioned panel (host.fs over the fake's mountpoints) —
   per-label lines in stepped accent shades plus a ghost "other", a legend
   of the labels, and tap-to-highlight. */
async function checkLinesPanel(page, label) {
  const card = page.locator('.card[data-panel-id="host.fs"]');
  // The fake serves 10 mountpoint series; default top_n 8 → 8 + "other".
  check(`${label}: lines panel draws top-8 lines plus other`,
    (await card.locator('path.lline').count()) === 8 &&
    (await card.locator('path.lother').count()) === 1,
    `lline=${await card.locator('path.lline').count()} lother=${await card.locator('path.lother').count()}`);
  check(`${label}: lines panel has no summed line or area`,
    (await card.locator('path.line').count()) === 0 &&
    (await card.locator('path.area').count()) === 0);
  check(`${label}: lines panel draws no ghost (it is the sum's history)`,
    (await card.locator('path.gline').count()) === 0);
  // The y axis follows the lines, not the sum: its max label sits below
  // the card's current sum value.
  const [axTop, cardVal] = await card.evaluate((el) => [
    el.querySelector('.chart-slot text.ax').textContent,
    el.querySelector('.v').textContent,
  ]);
  check(`${label}: axis is scaled to the lines, not the sum`,
    isFinite(parseFloat(axTop)) && isFinite(parseFloat(cardVal)) &&
    parseFloat(axTop) < parseFloat(cardVal),
    `axis "${axTop}" vs card value "${cardVal}"`);
  const items = card.locator('.legend .lg.lvl');
  check(`${label}: lines panel legend lists the nine lines`, (await items.count()) === 9,
    `got ${await items.count()}`);
  const labels = await items.allInnerTexts();
  // The fake's mount sizes are fixed, so the order is deterministic:
  // /mnt/data (256 GB) first, "other" last.
  check(`${label}: legend carries the labels, largest first, other last`,
    labels[0].includes('/mnt/data') && labels[labels.length - 1].includes('other'),
    JSON.stringify(labels));
  const shades = await card.locator('.legend .lg.lvl').evaluateAll(items =>
    items.map(it => getComputedStyle(it, '::before').opacity));
  check(`${label}: legend shades survive the page policy`,
    shades[0] === '1' && Number(shades[1]) < 1 && Number(shades[1]) > 0, JSON.stringify(shades));
  // Tap-to-highlight: the tapped line goes full, the rest dim; tapping
  // again restores the stepped shades.
  const mnt = card.locator('.legend .lg.lvl', { hasText: '/mnt/data' }).first();
  await mnt.click();
  const after = await card.evaluate((el) =>
    [...el.querySelectorAll('path.lline, path.lother')].map((p) =>
      [p.getAttribute('data-label'), p.style.strokeOpacity || p.getAttribute('stroke-opacity')]));
  const sel = after.find((p) => p[0] === '/mnt/data');
  const dim = after.filter((p) => p[0] !== '/mnt/data');
  check(`${label}: tapping the legend highlights the line and dims the rest`,
    !!sel && sel[1] === '1' && dim.length === 8 && dim.every((p) => p[1] === '0.2'),
    JSON.stringify(after));
  await mnt.click();
  const restored = await card.evaluate((el) =>
    [...el.querySelectorAll('path.lline, path.lother')].map((p) => p.style.strokeOpacity));
  check(`${label}: tapping again restores the shades`,
    restored.every((o) => o === ''), JSON.stringify(restored));
}

async function checkDeployTicks(page, label) {
  const dots = await page.locator('#trackSvg .deploydot').count();
  const lines = await page.locator('#trackSvg .deploy').count();
  check(`${label}: deploy tick drawn on track`, dots >= 1 && lines >= 1, `dots=${dots} lines=${lines}`);
  // deploy ticks are in the charts too, labelled with the version
  check(`${label}: deploy tick drawn in charts`, (await page.locator('.chart .deploy').count()) >= 1);
  const deplab = await page.locator('.chart .deplab').first().textContent().catch(() => null);
  check(`${label}: chart deploy tick labelled with version`, deplab && deplab.includes('v1.2.3'), `got "${deplab}"`);
  if (dots >= 1) {
    // the tooltip is a child <title> element, not an attribute
    const title = await page.locator('#trackSvg .deploydot title').first().textContent().catch(() => null);
    check(`${label}: deploy tick carries the note`, title && title.includes('v1.2.3'), `got "${title}"`);
  }
}

/* the time cursor lives in the URL. Feed items deep-link to their
 * moment, scrubbing writes ?at= back, arrow keys step, End = now. */
function fmtHM(ts) {
  // fmtClock in assets/app.js, stated in Curlew's zone (UTC: the test config has no [ui] timezone) and
  // named, as every clock is.
  const day = (t) => Date.parse(new Date(t * 1000).toISOString().slice(0, 10));
  const hm = new Date(ts * 1000).toISOString().slice(11, 16) + ' UTC';
  const days = Math.round((day(Date.now() / 1000) - day(ts)) / 86400000);
  if (days <= 0) return hm;
  if (days <= 1) return 'yesterday ' + hm;
  return new Date(ts * 1000).toLocaleDateString('en-GB', { timeZone: 'UTC', month: 'short', day: 'numeric' }) + ' ' + hm;
}

async function checkTimeCursor(page, label) {
  await page.goto(`${APP}/`, { waitUntil: 'domcontentloaded' });
  // Pick a feed item for web1: /entity/backend (the synthetic stale rule)
  // has no entity page. Once acked, web1's alert sits under the
  // acknowledged line, so open it first.
  const ackLine = page.locator('#sec-events [data-acked]');
  if (await ackLine.count()) await ackLine.click();
  const link = page.locator('a.item:not(.ent)[href*="/entity/web1"]').first();
  await pollUntil(async () => {
    const href = await link.getAttribute('href').catch(() => null);
    return href && /at=\d+/.test(href);
  }, 15000, 'a web1 feed item with an ?at= link');
  const at = parseInt((await link.getAttribute('href')).match(/at=(\d+)/)[1], 10);
  await link.click();
  await page.waitForURL(/\/entity\//, { timeout: 5000 });
  await page.waitForTimeout(400);
  // The cursor pins to the item's moment, clamped to the last sample (T1).
  // A just-fired event can sit a second or two past T1 when the rule query
  // and the series query straddle a second boundary in the same pass.
  const t1 = await page.evaluate(() => {
    const d = JSON.parse(document.getElementById('entity-data').textContent);
    const p = d.panels[0];
    return p.points[p.points.length - 1][0];
  });
  const want = Math.min(at, t1);
  const scrubLabel = async () =>
    (await page.locator('#scrubNow').innerText()).replace(/· live$/, '').trim();
  const shown = await scrubLabel();
  check(`${label}: feed item lands at its moment`, shown === fmtHM(want),
    `label="${shown}" want="${fmtHM(want)}" at=${at} t1=${t1}`);
  // review: a cursor at the live edge (T1) is "live" and the URL
  // drops ?at= (a reload later stays live); anywhere earlier it is pinned.
  check(`${label}: URL keeps the pinned cursor`,
    want < t1 ? page.url().includes(`at=${want}`) : !/[?&]at=/.test(page.url()), page.url());
  // The pinned path proper is checked after the ArrowLeft step below
  // (always earlier than T1, so the URL must carry it).

  await page.keyboard.press('ArrowLeft');
  await page.waitForTimeout(150);
  const stepped = await scrubLabel();
  check(`${label}: ArrowLeft steps back`, stepped !== shown, `before="${shown}" after="${stepped}"`);
  const atStep = parseInt((page.url().match(/at=(\d+)/) || [])[1], 10);
  check(`${label}: step writes the URL cursor`, atStep === want - 1800, `at=${want} want=${want - 1800}`);
  // The first card's value is the reading at the cursor, not "now"
  // (owner, 2026-10-03): it matches the series' last point at or before it.
  const cardVal = await page.evaluate((t) => {
    const p = JSON.parse(document.getElementById('entity-data').textContent).panels[0];
    let v = null;
    for (const pt of p.points) { if (pt[0] > t) break; if (isFinite(pt[1])) v = pt[1]; }
    const el = document.querySelector('.chart-slot[data-panel="' + p.id + '"]').parentNode.querySelector('h2 .hv .v');
    return { shown: el.textContent, v, unit: p.unit };
  }, atStep);
  const fmt = (v, u) => { const a = Math.abs(v); const s = a >= 100 ? v.toFixed(0) : a >= 10 ? v.toFixed(1) : v.toFixed(2); return u ? s + ' ' + u : s; };
  check(`${label}: card value follows the cursor`, cardVal.v != null && cardVal.shown === fmt(cardVal.v, cardVal.unit),
    JSON.stringify(cardVal));

  await page.keyboard.press('End');
  await page.waitForTimeout(150);
  check(`${label}: End returns to the live edge`, await page.locator('#scrubNow .live').count() === 1);

  const box = await page.locator('#track').boundingBox();
  await page.mouse.click(box.x + box.width * 0.5, box.y + box.height / 2);
  await page.waitForTimeout(150);
  const atMid = parseInt((page.url().match(/at=(\d+)/) || [])[1], 10);
  check(`${label}: track click updates the URL cursor`, atMid > 0 && atMid < at, `at=${at} mid=${atMid}`);
}

/* the live edge is the server's now, not the entity's last sample.
 * The page's series are shifted 2 h back (an entity whose data stopped);
 * a deep link 1 h ago lies after T1 but is still the past: it keeps its
 * feed and its ?at= instead of clamping to T1 and going live. */
/* S2: the entity page posts a fragment link's token with its form; with no
   token it says the link didn't acknowledge. The POST is intercepted, so web1 stays firing. */
async function checkFragmentAck(page, label) {
  const rule = 'host.temp.high', tok = 'ab'.repeat(16), ack = `**/alerts/${rule}/web1/ack`;
  let posted = null;
  await page.route(ack, (route) => { posted = route.request().postData(); return route.fulfill({ status: 204 }); });
  // The form can navigate before Firefox fires load. Wait for the POST itself below.
  await page.goto(`${APP}/entity/web1?ack=${rule}#token=${tok}`, { waitUntil: 'commit' });
  for (let i = 0; i < 50 && posted === null; i++) await page.waitForTimeout(100);
  check(`${label}: a fragment link posts its token`, posted === `token=${tok}`, String(posted));
  check(`${label}: the token leaves the address bar`, !page.url().includes(tok), page.url());
  await page.unroute(ack);
  await page.goto(`${APP}/entity/web1?ack=${rule}`);
  await page.locator('.item.landing.warn').waitFor({ timeout: 5000 }).catch(() => {});
  const line = await page.locator('.item.landing.warn .t').innerText().catch(() => '');
  check(`${label}: a link with no token says it didn't ack`, line === "The notification's link didn't acknowledge it", line);
  check(`${label}: no fragment link acked the alert`, (await alertState()) === 'firing');
}

async function checkStaleDeepLink(page, label) {
  const at = Math.floor(Date.now() / 1000) - 3600;
  await page.route('**/entity/web1?at=*', async (route) => {
    const resp = await route.fetch();
    const html = (await resp.text()).replace(
      /(<script type="application\/json" id="entity-data">)([\s\S]*?)(<\/script>)/,
      (_, a, json, b) => {
        const d = JSON.parse(json);
        for (const p of d.panels) for (const pt of p.points || []) pt[0] -= 7200;
        return a + JSON.stringify(d) + b;
      });
    await route.fulfill({ response: resp, body: html });
  });
  await page.goto(`${APP}/entity/web1?at=${at}`, { waitUntil: 'domcontentloaded' });
  await page.waitForTimeout(800); // past the 400 ms feed refetch
  check(`${label}: stale entity keeps a past ?at=`, page.url().includes(`at=${at}`), page.url());
  check(`${label}: stale entity at a past moment is not live`, await page.locator('#scrubNow .live').count() === 0);
  const shown = (await page.locator('#scrubNow').innerText()).trim();
  check(`${label}: stale entity's label is the linked moment`, shown === fmtHM(at), `label="${shown}" want="${fmtHM(at)}"`);
  const dataAt = await page.locator('#sec-events').getAttribute('data-at');
  check(`${label}: stale entity keeps the at-moment feed`, dataAt === String(at), `data-at=${dataAt}`);
  await page.unroute('**/entity/web1?at=*');
}

// the built-in look's light/dark toggle; a theme kit's own controls are the kit's to test.
async function setMode(page, mode) {
  const root = await page.evaluate(() => document.documentElement.getAttribute('data-theme'));
  if (root !== mode) await page.locator('[data-house-theme-toggle]').click();
}

async function checkThemeToggle(page, label, hasCharts) {
  // Colours are CSS classes over var(--…): the toggle must recolor the
  // charts without re-rendering a single byte of SVG.
  let preSig = null;
  let preStroke = null;
  if (hasCharts) {
    preSig = await svgSig(page);
    preStroke = await page.evaluate(() =>
      getComputedStyle(document.querySelector('.chart .line')).stroke);
  }
  await setMode(page, 'dark');
  const theme = await page.evaluate(() => document.documentElement.getAttribute('data-theme'));
  check(`${label}: theme toggles to dark`, theme === 'dark', `got ${theme}`);
  const stored = await page.evaluate(() => localStorage.getItem('curlew-theme'));
  check(`${label}: theme persisted`, stored === 'dark', `got ${stored}`);
  if (hasCharts) {
    const after = await svgSig(page);
    check(`${label}: charts recoloured with no re-render`, preSig.join() === after.join(),
      'SVG markup changed on theme toggle');
    const postStroke = await page.evaluate(() =>
      getComputedStyle(document.querySelector('.chart .line')).stroke);
    check(`${label}: chart line colour follows the theme`, preStroke !== postStroke,
      `before=${preStroke} after=${postStroke}`);
  }
  await setMode(page, 'light');
  check(`${label}: theme toggles back to light`,
    await page.evaluate(() => document.documentElement.getAttribute('data-theme')) === 'light');
  // leave a fresh context behind
  await page.evaluate(() => localStorage.removeItem('curlew-theme'));
}

/* ---------------- header search ---------------- */

// a phone's search row may be closed (Escape closes it); open it from its icon first.
async function askFill(page, text) {
  const box = page.locator('#askInput');
  if (!(await box.isVisible())) await page.locator('header.top .searchbtn').click();
  await box.fill(text);
}

async function checkAsk(page, label, onEntity) {
  // the header box is plain entity/series search —
  // live feed filter, Enter opens a unique entity, series query jumps
  // to the chart on entity pages. Client-side only.
  const box = page.locator('#askInput');
  check(`${label}: header search box present`, (await box.count()) === 1);
  // on a phone the search row is hidden until its top-bar icon opens it.
  const sbtn = page.locator('header.top .searchbtn');
  if (await sbtn.isVisible()) {
    check(`${label}: search hidden until asked for`, !(await box.isVisible()));
    await sbtn.click();
    check(`${label}: the search icon opens search, focused`,
      await box.isVisible() && await box.evaluate((el) => el === document.activeElement)
      && await sbtn.getAttribute('aria-expanded') === 'true');
  } else {
    check(`${label}: search always shown on a wide screen`, await box.isVisible());
  }
  // feed times inside the last 24 h read HH:MM, no day name.
  const whens = await page.locator('#rail .item:not(.ent) .when').allInnerTexts();
  check(`${label}: recent feed times are HH:MM and the zone`, whens.length > 0 && whens.every((w) => /^\d\d:\d\d UTC$/.test(w.trim())), JSON.stringify(whens));

  await askFill(page, 'deploy');
  await page.waitForTimeout(80);
  const visible = await page.evaluate(() =>
    [...document.querySelectorAll('#rail .item:not(.ent):not(.hide)')].map((i) => i.textContent));
  const hidden = await page.locator('#rail .item.hide, .fleetcard .item.hide').count();
  check(`${label}: query filters the feed`,
    visible.length >= 1 && visible.every((t) => /deploy/i.test(t)) && hidden >= 1,
    `visible=${JSON.stringify(visible)} hidden=${hidden}`);
  await askFill(page, '');
  await page.waitForTimeout(80);
  check(`${label}: clearing restores the feed`,
    (await page.locator('#rail .item.hide, .fleetcard .item.hide').count()) === 0);

  // a folded "Last 24 h" row is found by search and folds back when
  // the search clears (the fake fleet is too small to fold one, so fold it).
  const folded = await page.evaluate(() => {
    const el = document.querySelector('#tier-rest ~ .item');
    if (!el) return null;
    el.setAttribute('data-fold', '');
    el.hidden = true;
    el.id = 'foldProbe';
    return el.querySelector('.t').textContent.trim();
  });
  check(`${label}: a Last 24 h row exists to fold`, folded !== null);
  if (folded) {
    await askFill(page, folded);
    await page.waitForTimeout(80);
    // The row's own state: on a phone the rail may sit behind its tab.
    const shown = () => page.evaluate(() => {
      const el = document.getElementById('foldProbe');
      return !el.hidden && !el.classList.contains('hide');
    });
    check(`${label}: search finds a folded row`, await shown());
    // "+ N more" is hidden while searching (the folds are open). The fake
    // fleet is too small to fold, so add the button as the server would.
    const moreHidden = await page.evaluate(() => {
      const sec = document.getElementById('sec-events');
      const b = document.createElement('button');
      b.className = 'morebtn'; b.setAttribute('data-more', ''); b.id = 'moreProbe'; b.textContent = '+ 1 more';
      sec.appendChild(b);
      document.getElementById('askInput').dispatchEvent(new Event('input'));
      const hid = getComputedStyle(b).display === 'none';
      b.remove();
      return hid;
    });
    check(`${label}: "+ N more" is hidden while searching`, moreHidden);
    await askFill(page, '');
    await page.waitForTimeout(80);
    check(`${label}: clearing folds it again`, !(await shown()));
    await page.evaluate(() => {
      const el = document.getElementById('foldProbe');
      el.removeAttribute('data-fold');
      el.hidden = false;
      el.removeAttribute('id');
    });
  }

  if (onEntity) {
    // series search jumps to the matching chart and highlights it
    await askFill(page, 'temperature');
    await page.waitForTimeout(80);
    check(`${label}: series query highlights the matching chart`,
      (await page.locator('.card.hit:has(h2:has-text("cpu temperature"))').count()) === 1 &&
      (await page.locator('.card.hit').count()) === 1);
    await page.keyboard.press('Escape');
    check(`${label}: Esc clears the search`,
      (await page.locator('.card.hit').count()) === 0 && (await box.inputValue()) === '');
    // "/" focuses the box from anywhere outside a form control
    await page.evaluate(() => document.activeElement && document.activeElement.blur());
    await page.keyboard.press('/');
    check(`${label}: "/" focuses the search`,
      await page.evaluate(() => document.activeElement && document.activeElement.id === 'askInput'));
    await page.keyboard.press('Escape');
    // a time token moves the cursor, and is not a
    // text filter.
    const url0 = page.url();
    const before = parseInt(new URL(url0).searchParams.get('at') || '0', 10);
    await askFill(page, '-2h');
    await page.waitForTimeout(80);
    check(`${label}: a time token does not filter the feed`,
      (await page.locator('#rail .item.hide').count()) === 0);
    await page.keyboard.press('Enter');
    await page.waitForTimeout(150);
    const at = parseInt(new URL(page.url()).searchParams.get('at') || '0', 10);
    const want = Math.floor(Date.now() / 1000) - 7200;
    check(`${label}: "-2h" moves the cursor two hours back`,
      Math.abs(at - want) < 600 && at !== before, `at=${at} want~${want} before=${before}`);
    await askFill(page, '');
    await page.keyboard.press('Escape');
    await page.goto(url0);  // later checks expect the cursor where it was
  } else {
    // Enter opens an entity on a unique match (name or prefix)
    await askFill(page, 'web1');
    await page.keyboard.press('Enter');
    await page.waitForURL(/\/entity\/web1/);
    check(`${label}: Enter opens a unique entity match`, page.url().includes('/entity/web1'));
    await page.goto(`${APP}/`, { waitUntil: 'domcontentloaded' });
  }
}

/* ---------------- mobile run ---------------- */

/* the severity mark is the feed's first signal: a round dot,
   not a strip.
   Assert what is drawn, not just the class: every visible feed/entity row
   has a dot at least 8 px across painted in its severity token. */
/* Text tokens clear 4.5:1 on every background they sit on, in
 * every theme; amber bars keep --warn, amber text uses --warn-text. */
async function checkContrast(page, label) {
  for (const theme of ['light', 'dark']) {
    const bad = await page.evaluate((theme) => {
      const root = document.documentElement;
      const prev = root.getAttribute('data-theme');
      root.setAttribute('data-theme', theme);
      const cs = getComputedStyle(root);
      const hex = (n) => cs.getPropertyValue(n).trim();
      const lum = (h) => {
        const c = [1, 3, 5].map((i) => parseInt(h.slice(i, i + 2), 16) / 255)
          .map((x) => (x <= 0.03928 ? x / 12.92 : Math.pow((x + 0.055) / 1.055, 2.4)));
        return 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
      };
      const cr = (a, b) => { const x = lum(a), y = lum(b); return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05); };
      const out = ['--ink', '--ink-2', '--good', '--warn-text', '--bad', '--bg', '--surface', '--rail', '--recessed', '--control-line']
        .filter((n) => !/^#[0-9a-f]{6}$/i.test(hex(n))).map((n) => `${n} undefined`);
      for (const t of ['--ink', '--ink-2']) {
        for (const b of ['--bg', '--surface', '--rail', '--recessed']) {
          if (cr(hex(t), hex(b)) < 4.5) out.push(`${t} on ${b} ${cr(hex(t), hex(b)).toFixed(2)}`);
        }
      }
      for (const t of ['--good', '--warn-text', '--bad']) {
        for (const b of ['--bg', '--surface']) {
          if (cr(hex(t), hex(b)) < 4.5) out.push(`${t} on ${b} ${cr(hex(t), hex(b)).toFixed(2)}`);
        }
      }
      // control borders clear 3:1 against the page and the card behind them (WCAG 1.4.11).
      for (const b of ['--bg', '--surface']) {
        if (cr(hex('--control-line'), hex(b)) < 3) out.push(`--control-line on ${b} ${cr(hex('--control-line'), hex(b)).toFixed(2)}`);
      }
      if (prev === null) root.removeAttribute('data-theme'); else root.setAttribute('data-theme', prev);
      return out;
    }, theme);
    check(`${label}: ${theme} text tokens clear 4.5:1 and control borders 3:1`, bad.length === 0, bad.join('; '));
  }
  const op = await page.evaluate(() => {
    const a = document.querySelector('.item.acked');
    return a ? getComputedStyle(a).opacity : '1';
  });
  check(`${label}: acked items are not faded`, op === '1', `opacity ${op}`);
  // the controls use the --control-line border; on a phone the search text is 16 px.
  const ctl = await page.evaluate(() => {
    const probe = document.createElement('i');
    probe.style.color = getComputedStyle(document.documentElement).getPropertyValue('--control-line').trim();
    document.body.appendChild(probe);
    const want = getComputedStyle(probe).color; probe.remove();
    const off = ['.btn:not(.primary):not(#toastUndo)', '.ask']
      .filter((sel) => document.querySelector(sel) && getComputedStyle(document.querySelector(sel)).borderTopColor !== want);
    return { off, font: getComputedStyle(document.querySelector('.ask input')).fontSize, wide: innerWidth >= 900 };
  });
  check(`${label}: buttons and the search box use the --control-line border`, ctl.off.length === 0, ctl.off.join(', '));
  check(`${label}: search text is ${ctl.wide ? '13' : '16'} px`, ctl.font === (ctl.wide ? '13px' : '16px'), ctl.font);
}

async function checkBars(page, label) {
  const rows = await page.evaluate(() => {
    const css = getComputedStyle(document.documentElement);
    const tok = (n) => {
      const probe = document.createElement('span');
      probe.style.color = css.getPropertyValue(n).trim();
      document.body.appendChild(probe);
      const c = getComputedStyle(probe).color;
      probe.remove();
      return c;
    };
    const want = { page: tok('--bad'), warn: tok('--warn'), info: tok('--accent'), ok: tok('--good') };
    return [...document.querySelectorAll('.item')]
      .filter((el) => el.offsetParent !== null)
      .map((el) => {
        const bar = el.querySelector('.bar');
        const sev = ['page', 'warn', 'info', 'ok'].find((c) => el.classList.contains(c));
        const r = bar ? bar.getBoundingClientRect() : { width: 0, height: 0 };
        return { sev, w: r.width, h: r.height, bg: bar ? getComputedStyle(bar).backgroundColor : '', want: sev ? want[sev] : '' };
      })
      .filter((x) => x.sev);
  });
  check(`${label}: feed rows present for the bar check`, rows.length >= 2, `rows=${rows.length}`);
  const bad = rows.filter((r) => r.w < 8 || r.h !== r.w || r.bg !== r.want);
  check(`${label}: every severity dot is drawn (>= 8 px, round, severity colour)`, bad.length === 0,
    JSON.stringify(bad.slice(0, 3)));
}

/* a feed row reads title over one
   supporting line. The title gets at least half the row, and nothing is a
   sliver ("web1 / cpu / tem / per" was a 30 px column). */
async function checkRowGeometry(page, label) {
  const rows = await page.evaluate(() =>
    [...document.querySelectorAll('.item')]
      .filter((el) => el.offsetParent !== null && el.querySelector('.t'))
      .map((el) => {
        const t = el.querySelector('.t').getBoundingClientRect();
        const s = el.querySelector('.s');
        return {
          text: el.querySelector('.t').textContent.trim().slice(0, 30),
          ent: el.classList.contains('ent'),
          row: el.getBoundingClientRect().width,
          t: t.width,
          sBelow: s ? s.getBoundingClientRect().top >= t.bottom - 1 : true,
        };
      }));
  // Entity rows also carry a 96 px sparkline column (DESIGN §2 list
  // context), so they need a readable title, not half the row.
  const narrow = rows.filter((r) => r.t < 40 || (r.ent ? r.t < 96 : r.t < r.row * 0.5));
  check(`${label}: row titles take at least half the row (entity rows >= 96 px)`, rows.length > 0 && narrow.length === 0,
    JSON.stringify(narrow.slice(0, 3)));
  check(`${label}: the supporting line sits under the title`, rows.every((r) => r.sBelow),
    JSON.stringify(rows.filter((r) => !r.sBelow).slice(0, 3)));
  check(`${label}: no sparkline inside a feed item`,
    (await page.locator('.item:not(.ent) .spark').count()) === 0);
}

async function runMobile(browser) {
  console.log('\n== mobile 390x844');
  // the phone is in India (UTC+5:30) and Curlew's zone is UTC (no [ui] timezone in the test config).
  const ctx = await browser.newContext({ viewport: { width: 390, height: 844 }, deviceScaleFactor: 2, timezoneId: 'Asia/Kolkata' });
  const page = await ctx.newPage();
  const errs = [];
  collectPageErrors(page, errs);
  const M = 'mobile';

  await ensureFiring();

  await checkFleet(page, M);
  await checkBadge(page, M, true);
  await checkBars(page, M);
  await checkRowGeometry(page, M);
  await checkAsk(page, M, false);
  check(`${M}: search text is 16 px, so the phone does not zoom on focus`,
    await page.evaluate(() => getComputedStyle(document.querySelector('.ask input')).fontSize) === '16px');

  await page.screenshot({ path: `${SHOTS}/mobile-home.png` });
  // clocks drawn in the browser use Curlew's zone, not the phone's: whole-hour track labels (":30" in
  // India), the scrub clock and the chart axes all in UTC.
  check(`${M}: page names Curlew's zone`, await page.evaluate(() => document.documentElement.dataset.tz) === 'UTC');
  const tl = await page.evaluate(() => [...document.querySelectorAll('#trackSvg text.tl')].map((t) => t.textContent));
  check(`${M}: track labels are in Curlew's zone, not the phone's`, tl.length > 0 && tl.every((t) => /^\d\d:00$/.test(t)), JSON.stringify(tl));
  const sn = await page.locator('#scrubNow').innerText();
  check(`${M}: scrub clock names Curlew's zone`, /^\d\d:\d\d UTC/.test(sn.trim()), `got "${sn}"`);
  const utcNow = new Date().toISOString().slice(11, 16);
  check(`${M}: scrub clock is Curlew's time`, sn.includes(utcNow) || sn.includes(new Date(Date.now() - 60000).toISOString().slice(11, 16)), `got "${sn}", UTC ${utcNow}`);

  // the bottom bar is the rail's section buttons.
  await checkBar(page, M);

  // web1 carries the extra host.fs lines panel.
  await checkEntityPage(page, 'web1', M, 5, 1); // disk used; disk write is a card per disk

  // on the entity page the fifth button is the entity's name; it
  // shows the entity pane (the stage, with an h1 of the name).
  {
    const btn = page.locator('nav.tabs button[data-tab="entity"]');
    check(`${M}: entity button is labelled with the name and aria-labelled`,
      (await btn.innerText()).trim() === 'web1'
      && (await btn.getAttribute('aria-label')) === 'web1 charts');
    await page.locator('nav.tabs button[data-tab="feed"]').click();
    await btn.click();
    const h1 = (await page.locator('main .stage h1').innerText().catch(() => '')).trim();
    check(`${M}: entity-name button shows the entity pane`,
      (await page.locator('main .stage').isVisible()) && !(await page.locator('.rail').isVisible())
      && h1.startsWith('web1'), `h1="${h1}"`);
  }

  await checkLinesPanel(page, M);
  await checkAsk(page, M, true);
  // the chart axes and a typed "HH:MM" are in Curlew's zone (UTC here), not the phone's (+5:30).
  const utcHM = (t) => new Date(t * 1000).toISOString().slice(11, 16);
  const typed = Math.floor(Date.now() / 1000 / 60) * 60 - 30 * 60;
  await askFill(page, utcHM(typed));
  await page.press('.ask input', 'Enter');
  await page.waitForTimeout(400);
  const cur = (await page.locator('#scrubNow').innerText()).trim();
  // in the first half hour after midnight UTC the typed time is yesterday's, and the label says so
  check(`${M}: a typed HH:MM is Curlew's time`, cur.replace(/^yesterday /, '').startsWith(utcHM(typed) + ' UTC'),
    `typed ${utcHM(typed)}, got "${cur}"`);
  // Charts keep a fixed 6 h span ending at the cursor; a start label that fits reads 6 h before it.
  const starts = await page.evaluate(() => [...document.querySelectorAll('svg.chart text.ax:not(.yl):not([text-anchor])')].map((t) => t.textContent));
  check(`${M}: chart axes are in Curlew's zone`, starts.length > 0 && starts.every((t) => t === utcHM(typed - 6 * 3600)),
    `${JSON.stringify(starts)}, want ${utcHM(typed - 6 * 3600)}`);
  await askFill(page, '');
  await page.press('.ask input', 'Escape');
  check(`${M}: Escape closes the phone's search and returns to its icon`,
    !(await page.locator('#askInput').isVisible())
    && await page.evaluate(() => document.activeElement === document.querySelector('.searchbtn')));
  await page.keyboard.press('End');
  // the summary card carries the page's one weighted action
  check(`${M}: summary card present`, await page.locator('.card.sumcard').count() === 1);
  // One key above the charts; only a lines panel keeps a legend.
  // web1's charts carry the v1.2.3 deploy mark, so the host's key names it.
  check(`${M}: the key names the change mark`,
    (await page.locator('.legend.key .lg.dep').innerText()).trim() === 'change');
  check(`${M}: one chart key, legends only on lines panels`,
    (await page.locator('.legend.key').count()) === 1
    && (await page.locator('.card .legend').count()) === (await page.locator('.card .legend:has(.lg.lvl)').count()));
  const clipped = await page.evaluate(() =>
    [...document.querySelectorAll('.chart-slot svg')].flatMap((svg) => {
      const b = svg.getBoundingClientRect();
      return [...svg.querySelectorAll('text.ax, text.deplab')]
        .map((t) => t.getBoundingClientRect())
        .filter((r) => r.left < b.left - 0.5 || r.right > b.right + 0.5)
        .map((r) => [Math.round(r.left - b.left), Math.round(b.right - r.right)]);
    }));
  check(`${M}: chart labels are not clipped`, clipped.length === 0, JSON.stringify(clipped.slice(0, 4)));
  // Deploy labels sit over every line and never touch each other or the objective label.
  const badDeplabs = await page.evaluate(() =>
    [...document.querySelectorAll('.chart-slot svg')].flatMap((svg) => {
      const kids = [...svg.children], labs = [...svg.querySelectorAll('text.deplab')];
      const lastMark = Math.max(...kids.map((k, i) => (k.matches('path, line') ? i : -1)));
      const boxes = [...labs, ...svg.querySelectorAll('text.objlab')].map((t) => t.getBoundingClientRect());
      const touch = boxes.some((a, i) => boxes.slice(i + 1).some((b) =>
        a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top));
      return labs.some((t) => kids.indexOf(t) < lastMark) || touch ? [svg.getAttribute('aria-label')] : [];
    }));
  check(`${M}: deploy labels drawn on top, apart`, badDeplabs.length === 0, JSON.stringify(badDeplabs));
  // the firing temp alert (a page) colours the health band.
  check(`${M}: fired page alert is a band on the track`, (await page.locator('#trackSvg rect.fire.page').count()) >= 1);
  // a host card is
  // its headline and alerts; the charts carry the numbers.
  check(`${M}: host summary card has no stats row`, await page.locator('.card.sumcard .stat').count() === 0);
  check(`${M}: summary headline present`, await page.locator('.card.sumcard .headline').count() === 1);
  check(`${M}: deploy pill beside the description`, await page.locator('p.desc .deploy-pill').count() === 1);
  check(`${M}: exactly one primary action`, await page.locator('.btn.primary').count() === 1,
    `got ${await page.locator('.btn.primary').count()}`);
  check(`${M}: silence is secondary`, await page.locator('.card.sumcard button:has-text("Silence 4 h")').count() === 1);
  // 44 px hit areas on a phone.
  for (const sel of ['[data-house-theme-toggle]', '.crumbs a']) {
    const b = await page.locator(sel).first().boundingBox();
    check(`${M}: ${sel} is a 44 px target`, !!b && b.height >= 44, JSON.stringify(b));
  }
  await checkDeployTicks(page, M);
  // the phone's top bar fits: no tab cut off, nothing scrolls sideways.
  const fit = await page.evaluate(() => [...document.querySelectorAll('header.top, header.top .navtabs')]
    .map((el) => el.scrollWidth - el.clientWidth));
  check(`${M}: the top bar fits a phone`, fit.every((d) => d <= 0), JSON.stringify(fit));
  // behind [sign_in] a theme kit's 44 px app-menu chevron joins the bar; the suite runs without it, so leave room.
  const spare = await page.evaluate(() => document.querySelector('header.top .flex1').getBoundingClientRect().width
    - (document.querySelector('header.top .house-switcher-btn') ? 0 : 44));
  check(`${M}: room in the top bar for the app menu`, spare >= 0, `${spare} px spare`);
  // a phone's time panel has no hint line and stays slim (117 px in v0.9.0, 66 px since).
  check(`${M}: no scrub hint on a phone`, !(await page.locator('#scrubHint').isVisible()));
  const scrubH = (await page.locator('.scrub').boundingBox()).height;
  check(`${M}: slim time panel`, scrubH <= 80, `${scrubH} px`);
  for (const b of await page.locator('.scrub .win button').all()) {
    const r = await b.evaluate((el) => { const a = el.getBoundingClientRect(), s = getComputedStyle(el, '::after');
      return a.height + parseFloat(s.top) * -1 + parseFloat(s.bottom) * -1; });
    check(`${M}: window button keeps a 44 px hit area`, r >= 44, `${r} px`);
  }
  const cols = await page.evaluate(() =>
    getComputedStyle(document.querySelector('.grid.two')).gridTemplateColumns.split(' ').length);
  check(`${M}: single-column grid on narrow screens`, cols === 1, `got ${cols}`);
  // temp is in the hot band -> warn tone on the temperature card
  const tempCard = page.locator('.card:has([data-panel="host.temp"]) h2 .v');
  const tone = await tempCard.getAttribute('class');
  const tempVal = await tempCard.innerText();
  check(`${M}: hot temp card shows warn tone`, tone.includes('warn'), `class="${tone}" val="${tempVal}"`);
  check(`${M}: temp value rendered with unit`, /°C$/.test(tempVal.trim()), `got "${tempVal}"`);
  await checkThemeToggle(page, M, true);
  check(`${M}: metric picker search is 16 px, so the phone does not zoom on focus`,
    await page.evaluate(() => getComputedStyle(document.getElementById('pickerSearch')).fontSize) === '16px');
  await page.screenshot({ path: `${SHOTS}/mobile-entity-web1.png` });

  await checkEntityPage(page, 'scorer', M, 3);
  await page.screenshot({ path: `${SHOTS}/mobile-entity-scorer.png` });

  // the logs layer on the service page
  await checkLogsLayer(page, 'scorer', M, 'batch scored', `${SHOTS}/mobile-logs-scorer.png`);

  // alert page: firing item + ack
  await page.goto(`${APP}/alerts`, { waitUntil: 'domcontentloaded' });
  const item = page.locator('.alert-item');
  check(`${M}: one active alert`, await item.count() === 1, `got ${await item.count()}`);
  const itemText = await item.first().innerText();
  // the title carries the displayed quantity (the temperature in the
  // hot band, ~72 °C), not the rule's margin over 68.
  const hot = /web1 is running hot \((\d+\.\d) °C\)/.exec(itemText);
  check(`${M}: alert summary narrates the quantity`, !!hot && parseFloat(hot[1]) > 68, itemText);
  check(`${M}: alert shows entity + state`, itemText.includes('web1') && itemText.includes('firing'));
  check(`${M}: acknowledge button present`, await page.locator('.alert-item button:has-text("Acknowledge")').count() === 1);
  check(`${M}: no primary on /alerts`, await page.locator('.btn.primary').count() === 0);
  check(`${M}: New silence fields are 16 px, so the phone does not zoom on focus`,
    await page.evaluate(() => { const els = [...document.querySelectorAll('.silence-form select, .silence-form input[type=text]')];
      return els.length === 4 && els.every((e) => getComputedStyle(e).fontSize === '16px'); }));
  // Acknowledge and Undo reload with the item where it was, not at the top
  // (owner, 11 Nov): a short window with the panel scrolled, so a reload
  // that lost the position would move the item down.
  {
    const p2 = await ctx.newPage();
    await p2.setViewportSize({ width: 390, height: 300 });
    await p2.goto(`${APP}/alerts`, { waitUntil: 'domcontentloaded' });
    await p2.evaluate(() => { document.querySelector('.alert-item').closest('.stage').scrollTop = 120; });
    for (const [tap, then] of [['Acknowledge', 'Undo'], ['Undo', 'Acknowledge']]) {
      const before = (await p2.locator('.alert-item').boundingBox()).y;
      await p2.locator(`.alert-item button:has-text("${tap}")`).click();
      await p2.locator(`.alert-item button:has-text("${then}")`).waitFor({ timeout: 10000 }).catch(() => {});
      await p2.waitForTimeout(300);
      const after = (await p2.locator('.alert-item').boundingBox()).y;
      const y = await p2.evaluate(() => document.querySelector('.alert-item').closest('.stage, .rail').scrollTop);
      check(`${M}: after ${tap} the item stays where it was`, Math.abs(after - before) < 30 && y > 0, JSON.stringify({ before, after, y }));
    }
    await p2.close();
  }
  await page.locator('.alert-item button:has-text("Acknowledge")').click();
  // until the reload, the tapped button says what it is doing and takes no second tap.
  const busy = page.locator('.alert-item button:has-text("Acknowledging…")');
  check(`${M}: the tapped button reads Acknowledging… and is disabled`,
    (await busy.count()) === 1 && await busy.isDisabled());
  // no toast; the item itself says it is acknowledged and offers Undo.
  await page.locator('.alert-item .acked-line').waitFor({ timeout: 10000 }).catch(() => {});
  check(`${M}: alert acknowledged`, /^Acknowledged at \d\d:\d\d [A-Z]{3,4}$/.test(await page.locator('.alert-item .acked-line').innerText().catch(() => '')));
  check(`${M}: no ack toast`, !(await page.locator('#toast').isVisible()));
  const ab = await page.locator('.alert-item .acked-line').boundingBox();
  const ub = await page.locator('.alert-item button:has-text("Undo")').boundingBox();
  check(`${M}: Undo sits beside the acked line`, !!ab && !!ub && Math.abs((ab.y + ab.height / 2) - (ub.y + ub.height / 2)) < 8 && ub.width < 200 && ub.height >= 44, JSON.stringify([ab, ub]));
  await page.screenshot({ path: `${SHOTS}/mobile-alerts-acked.png` });
  await page.locator('.alert-item button:has-text("Undo")').click();
  await page.locator('.alert-item button:has-text("Acknowledge")').waitFor({ timeout: 10000 }).catch(() => {});
  check(`${M}: Undo puts it back to firing`, await page.locator('.alert-item button:has-text("Acknowledge")').count() === 1);
  await page.locator('.alert-item button:has-text("Acknowledge")').click();
  await page.locator('.alert-item .acked-line').waitFor({ timeout: 10000 }).catch(() => {});

  // event feed shows the firing event
  const ev = await page.locator('.ev').allInnerTexts();
  check(`${M}: recent events listed`, ev.length >= 1 && ev.some((t) => t.includes('firing')), JSON.stringify(ev));

  // resolve: cold band, alert clears
  await ensureResolved();
  await page.goto(`${APP}/alerts`, { waitUntil: 'domcontentloaded' });
  // with the alert gone and data fresh, the fleet word recovers.
  // The brand header is global, so it is readable from this page.
  check(`${M}: fleet word back to ok after resolve`,
    await page.locator('.fleetsub').innerText() === '1 service · 1 host · ok');

  check(`${M}: resolved -> nothing firing`,
    await page.locator('.empty:has-text("Nothing firing")').count() === 1);
  const ev2 = await page.locator('.ev').allInnerTexts();
  check(`${M}: resolved event recorded`, ev2.some((t) => t.includes('resolved')), JSON.stringify(ev2));
  await page.goto(`${APP}/`, { waitUntil: 'domcontentloaded' });
  // the feed itself collapses the resolve to a count, not a raw event.
  // "overnight" only 00:00–07:00, otherwise "resolved since HH:MM".
  // the hot-web1 rule is a page, so its resolve is its own sentence
  // row under "Last 24 h" (fired HH:MM UTC, resolved HH:MM UTC: times carry the zone), not a count.
  const resRow = await page.locator('#tier-rest ~ .item').filter({ hasText: /fired \d\d:\d\d UTC, resolved \d\d:\d\d UTC/ }).count();
  check(`${M}: resolved page keeps its own row`, resRow >= 1,
    `got ${resRow}: ${(await page.locator('#sec-events').innerText().catch(() => '(no feed)')).replace(/\s+/g, ' ').slice(0, 400)}`);
  await checkBadge(page, M, false);

  check(`${M}: no uncaught page errors`, errs.length === 0, errs.join(' | '));
  await ctx.close();
}

/* ---------------- desktop run ---------------- */

/* add a metric with the picker, see the card, undo;
   hide a built-in card, undo. The whole journey, end to end. */
async function checkPins(page, label) {
  await page.goto(`${APP}/entity/web1`, { waitUntil: 'domcontentloaded' });
  const before = await page.locator('.chart-slot').count();
  // keyboard and focus. The sheet makes the page behind it inert and gives focus back on Esc;
  // the layer tabs move with the arrow keys; the ⋯ menu gives focus back on Esc.
  await page.locator('#addMetric').click();
  await page.waitForSelector('#picker:not([hidden])', { timeout: 10000 });
  check(`${label}: the page behind the open picker is inert`, await page.evaluate(() => document.querySelector('.app').inert));
  await page.keyboard.press('Escape');
  check(`${label}: Esc closes the picker, un-inerts the page and refocuses + Add a metric`,
    await page.evaluate(() => !document.querySelector('.app').inert && document.activeElement.id === 'addMetric'));
  await page.locator('#layers button[data-layer="overview"]').focus();
  await page.keyboard.press('ArrowRight');
  check(`${label}: → moves to the Logs tab and selects it`, await page.evaluate(() =>
    document.activeElement.dataset.layer === 'logs' && document.activeElement.getAttribute('aria-selected') === 'true'));
  await page.keyboard.press('Home');
  check(`${label}: Home goes back to Overview`, await page.evaluate(() =>
    document.activeElement.dataset.layer === 'overview' && document.activeElement.tabIndex === 0));
  const menuBtn = page.locator('.card[data-panel-id="host.disk"] .cardmenu');
  await menuBtn.click();
  check(`${label}: the ⋯ button says it is expanded`, (await menuBtn.getAttribute('aria-expanded')) === 'true');
  await page.keyboard.press('Escape');
  check(`${label}: Esc closes the menu and refocuses ⋯`, (await page.locator('.menu').count()) === 0 &&
    await menuBtn.evaluate((el) => el === document.activeElement && el.getAttribute('aria-expanded') === 'false'));
  await page.locator('#addMetric').click();
  await page.waitForSelector('#picker:not([hidden]) .pick-row', { timeout: 10000 });
  const suggested = await page.locator('.pick-row[data-suggest]').allInnerTexts();
  check(`${label}: picker suggests host charts`, suggested.some((t) => /load \(1 min\)/.test(t)), JSON.stringify(suggested));
  await page.locator('#pickerSearch').fill('network');
  const shown = await page.locator('.pick-row:not([hidden])').count();
  check(`${label}: picker search narrows the list`, shown >= 1 && shown < (await page.locator('.pick-row').count()), `shown=${shown}`);
  await page.locator('#pickerSearch').fill('');
  await page.locator('.pick-row[data-suggest="load1"]').click();
  await page.waitForSelector('#pickAdd', { timeout: 10000 });
  check(`${label}: preview draws a 6 h sparkline`, (await page.locator('#pickerPreview svg path.line').count()) === 1);
  check(`${label}: scope defaults to all hosts`, await page.locator('input[name=scope][value=kind]').isChecked());
  await Promise.all([page.waitForNavigation({ timeout: 10000 }), page.locator('#pickAdd').click()]);
  await page.waitForSelector('.card[data-panel-id^="pin."]', { timeout: 10000 });
  check(`${label}: the pinned card appears`, (await page.locator('.chart-slot').count()) === before + 1);
  check(`${label}: toast offers Undo`, await page.locator('#toast:not([hidden]) #toastUndo').isVisible());
  await Promise.all([page.waitForNavigation({ timeout: 10000 }), page.locator('#toastUndo').click()]);
  await page.waitForTimeout(300);
  check(`${label}: Undo removes the card`, (await page.locator('.card[data-panel-id^="pin."]').count()) === 0);
  // Hide a built-in card on this host only, then undo.
  await page.locator('.card[data-panel-id="host.disk"] .cardmenu').click();
  await Promise.all([page.waitForNavigation({ timeout: 10000 }), page.locator('.menu button:has-text("Hide on web1")').click()]);
  check(`${label}: hidden card is gone`, (await page.locator('.card[data-panel-id="host.disk"]').count()) === 0);
  await Promise.all([page.waitForNavigation({ timeout: 10000 }), page.locator('#toastUndo').click()]);
  await page.waitForTimeout(300);
  check(`${label}: Undo shows it again`, (await page.locator('.card[data-panel-id="host.disk"]').count()) === 1);
  await page.goto(`${APP}/catalog`, { waitUntil: 'domcontentloaded' });
  check(`${label}: catalog page lists the built-in panels`, (await page.locator('.frow:has-text("cpu temperature")').count()) === 1);
}

async function runDesktop(browser) {
  console.log('\n== desktop 1440x900');
  const ctx = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const page = await ctx.newPage();
  const errs = [];
  collectPageErrors(page, errs);
  const D = 'desktop';

  await ensureFiring();

  await checkFleet(page, D);
  await checkBadge(page, D, true);
  await checkBars(page, D);
  await checkRowGeometry(page, D);
  await checkAsk(page, D, false);
  await page.screenshot({ path: `${SHOTS}/desktop-home.png` });

  await checkEntityPage(page, 'web1', D, 5, 1); // disk used is a lines panel; disk write a card per disk
  await checkLinesPanel(page, D);
  await checkAsk(page, D, true);
  await checkFragmentAck(page, D);
  await page.goto(`${APP}/entity/web1`, { waitUntil: 'domcontentloaded' });
  // summary card — the only primary button, and ack from here
  // round-trips to the entity page, not /alerts
  check(`${D}: summary card present`, await page.locator('.card.sumcard').count() === 1);
  check(`${D}: exactly one primary action`, await page.locator('.btn.primary').count() === 1,
    `got ${await page.locator('.btn.primary').count()}`);
  await page.locator('.card.sumcard button:has-text("Acknowledge")').click();
  await page.waitForURL(/\/entity\/web1/);
  // The button reads "Acknowledging…" until the reload, so wait for the reloaded headline, not for the button to go.
  await page.waitForFunction(() => /acknowledged/.test(document.querySelector('.card.sumcard .headline')?.textContent || ''),
    null, { timeout: 10000 }).catch(() => {});
  // the acknowledged alert leaves the card; its headline says so.
  const headline = await page.locator('.card.sumcard .headline').innerText().catch((e) => String(e));
  const acks = await page.locator('.card.sumcard button:has-text("Acknowledge")').count();
  check(`${D}: ack round-trips to the entity page`, /acknowledged/.test(headline) && acks === 0,
    JSON.stringify({ url: page.url(), headline, acks }));
  // the acknowledged alert leaves "Needs you" for one folded line.
  // The feed follows at the next poll pass.
  const ackLine = page.locator('#sec-events [data-acked]');
  await pollUntil(async () => {
    await page.reload({ waitUntil: 'domcontentloaded' });
    return await ackLine.count() === 1;
  }, 30000, 'the acked line').catch(() => {});
  check(`${D}: acked alert folds under one line`,
    /^1 acknowledged, still firing for /.test(await ackLine.innerText())
    && !(await page.locator('#sec-events .item.acked').first().isVisible()));
  await ackLine.click();
  check(`${D}: the acked line opens its rows`,
    await page.locator('#sec-events .item.acked:has-text("web1 is running hot")').isVisible());
  await checkDeployTicks(page, D);
  const hint = await page.locator('#scrubHint').innerText();
  check(`${D}: desktop scrub hint`, hint === 'drag or use ← → to travel · charts show the 6 h before the cursor', `got "${hint}"`);
  const cols = await page.evaluate(() =>
    getComputedStyle(document.querySelector('.grid.two')).gridTemplateColumns.split(' ').length);
  check(`${D}: two-column grid on wide screens`, cols === 2, `got ${cols}`);
  await checkThemeToggle(page, D, true);
  await checkContrast(page, D);

  // scrub: click left third of the track -> leaves the live edge
  const sigBefore = await svgSig(page);
  const box = await page.locator('#track').boundingBox();
  await page.mouse.click(box.x + box.width * 0.3, box.y + box.height / 2);
  await page.waitForTimeout(100);
  check(`${D}: track click travels back in time`, await page.locator('#scrubNow .live').count() === 0);
  const sigAfter = await svgSig(page);
  check(`${D}: charts follow the scrub`, sigBefore.join() !== sigAfter.join(),
    'chart SVG unchanged after scrub');
  // the feed follows the cursor once the scrub settles —
  // hours back, before this run's alert fired, nothing needs you.
  const feedHead = () => page.evaluate(() => document.querySelector('#sec-events .feed-h span').textContent.trim());
  const swapped = await page.waitForFunction(
    () => /^at ([A-Z][a-z]{2} |\d{1,2} [A-Z][a-z]{2} )?\d\d:\d\d [A-Z]{3,4}$/.test(document.querySelector('#sec-events .feed-h span').textContent.trim()),
    null, { timeout: 5000 }).then(() => true, () => false);
  check(`${D}: the feed follows the cursor`, swapped, `head "${await feedHead()}"`);
  check(`${D}: the past feed is before the alert`,
    (await page.locator('#sec-events .item:has-text("running hot")').count()) === 0 &&
    (await page.locator('#sec-events .empty:has-text("Quiet")').count()) === 1);
  // back to live with End (there is no 24h button any more)
  await page.keyboard.press('End');
  await page.waitForTimeout(100);
  const relive = await page.waitForFunction(
    () => /^updated /.test(document.querySelector('#sec-events .feed-h span').textContent.trim()),
    null, { timeout: 5000 }).then(() => true, () => false);
  check(`${D}: back at the live edge the feed is live again`,
    relive && (await page.locator('#sec-events .item:has-text("running hot")').count()) >= 1,
    `head "${await feedHead()}"`);

  // scrub works on any chart, not just the track
  const cbox = await page.locator('.chart-slot svg.chart').first().boundingBox(); // not the rail sparklines
  // review: no ?at= means the live edge (later than any cursor).
  const atOf = (u) => { const v = new URL(u).searchParams.get('at'); return v ? parseInt(v, 10) : Infinity; };
  const atBefore = atOf(page.url());
  await page.mouse.click(cbox.x + cbox.width * 0.25, cbox.y + cbox.height / 2);
  await page.waitForTimeout(100);
  check(`${D}: chart click travels back in time`, await page.locator('#scrubNow .live').count() === 0);
  const atAfter = atOf(page.url());
  check(`${D}: chart scrub rewinds the cursor`, atAfter < atBefore, `at ${atBefore} -> ${atAfter}`);
  // back to live again so the later checks start live
  await page.keyboard.press('End');
  await page.waitForTimeout(100);
  await page.screenshot({ path: `${SHOTS}/desktop-entity-web1.png` });

  // layer tabs — Services shows the host's services and hides the
  // charts; Overview brings them back. (The logs layer lands with the fake
  // backend's logs endpoint, which the suite's config does not enable.)
  await page.locator('#layers button[data-layer="services"]').click();
  await page.waitForTimeout(50);
  check(`${D}: services layer shows the scorer link`,
    await page.locator('section[data-pane="services"] a.item[href="/entity/scorer"]').isVisible());
  check(`${D}: services layer hides the charts`,
    (await page.locator('section[data-pane="overview"]').getAttribute('hidden')) !== null);
  check(`${D}: services tab carries the on class`,
    (await page.locator('#layers button[data-layer="services"]').getAttribute('class')) === 'on');
  check(`${D}: layer choice is in the URL`,
    new URL(page.url()).searchParams.get('l') === 'services');
  await page.locator('#layers button[data-layer="overview"]').click();
  await page.waitForTimeout(50);
  check(`${D}: overview layer brings the charts back`,
    await page.locator('section[data-pane="overview"] .chart-slot svg.chart').first().isVisible());
  check(`${D}: URL drops the layer back to overview`,
    new URL(page.url()).searchParams.get('l') === null);

  // the overview's "logs →" link opens the layer keeping the
  // cursor; the pattern that only exists after the seeded 1 h-old web1
  // deploy is flagged "new since v1.2.3", the long-running thermal
  // pattern is not.
  const logsLink = page.locator('section[data-pane="overview"] .logslink');
  check(`${D}: overview carries a logs link`, (await logsLink.count()) === 1);
  await logsLink.click();
  await page.waitForFunction(() => {
    const p = document.getElementById('patterns');
    return p && !p.textContent.includes('Loading…');
  });
  check(`${D}: logs link shows the logs pane`,
    await page.locator('section[data-pane="logs"]').isVisible());
  check(`${D}: logs link puts l=logs in the URL`,
    new URL(page.url()).searchParams.get('l') === 'logs');
  const usbPat = page.locator(
    '#patterns .pattern:has(.m:has-text("usb #-#: new high-speed USB device number #"))');
  check(`${D}: the post-deploy usb pattern is present`, (await usbPat.count()) === 1,
    `got ${await usbPat.count()}`);
  const usbD = usbPat.locator('.d');
  check(`${D}: usb pattern flagged new since the deploy`,
    (await usbD.first().getAttribute('class')).includes('up') &&
    (await usbD.first().innerText()) === 'new since v1.2.3',
    `class="${await usbD.first().getAttribute('class')}" text="${await usbD.first().innerText()}"`);
  const thermPat = page.locator('#patterns .pattern:has(.m:has-text("thermal: cpu temp"))');
  check(`${D}: the thermal pattern is not flagged`,
    (await thermPat.count()) >= 1 &&
    !((await thermPat.first().locator('.d').getAttribute('class')) || '').includes('up'),
    `class="${await thermPat.first().locator('.d').getAttribute('class')}"`);
  // back to overview so the later checks start as before
  await page.locator('#layers button[data-layer="overview"]').click();
  await page.waitForTimeout(50);
  check(`${D}: logs link test returns to overview`,
    await page.locator('section[data-pane="overview"]').isVisible());

  // the logs layer — web1 (host pane: the node stream plus the
  // services' lines from that host) and scorer (its own service stream)
  await checkLogsLayer(page, 'web1', D, 'thermal: cpu temp');
  await page.goto(`${APP}/entity/scorer`, { waitUntil: 'domcontentloaded' });
  await page.waitForTimeout(200);
  await checkLogsLayer(page, 'scorer', D, 'batch scored', `${SHOTS}/desktop-logs-scorer.png`);

  await checkTimeCursor(page, D);
  await checkStaleDeepLink(page, D);

  // unknown / bad entity names
  const r404 = await page.goto(`${APP}/entity/nope`, { waitUntil: 'domcontentloaded' });
  check(`${D}: unknown entity 404s`, r404.status() === 404);
  const r404b = await page.goto(`${APP}/entity/bad!name`, { waitUntil: 'domcontentloaded' });
  check(`${D}: hostile entity name 404s`, r404b.status() === 404);

  // silences: create, verify, remove
  await page.goto(`${APP}/alerts`, { waitUntil: 'domcontentloaded' });
  // New silence opens on a tap.
  check(`${D}: New silence starts folded`, !(await page.locator('.silence-form select[name="rule_id"]').isVisible()));
  await page.locator('.silence-form summary').click();
  await page.locator('.silence-form select[name="rule_id"]').selectOption('host.temp.high');
  await page.locator('.silence-form select[name="entity"]').selectOption('web1');
  await page.locator('.silence-form input[name="comment"]').fill('test silence');
  check(`${D}: silence duration defaults to 4h`,
    await page.locator('.silence-form select[name="duration"]').inputValue().then((v) => v === '14400'));
  // the button says how far the silence reaches.
  check(`${D}: silence button names its reach`,
    await page.locator('.silence-form button[type="submit"]').innerText() === 'Silence host.temp.high on web1 for 4 h');
  await Promise.all([
    page.waitForNavigation({ waitUntil: 'domcontentloaded', timeout: 10000 }),
    page.locator('.silence-form button[type="submit"]').click()
  ]);
  await page.locator('.silence:not(.ended)').first().waitFor({ timeout: 10000 });
  const sil = page.locator('.silence:not(.ended)');
  check(`${D}: silence listed`, await sil.count() === 1, `got ${await sil.count()}`);
  const silText = await sil.first().innerText();
  check(`${D}: silence shows target + comment`, silText.includes('host.temp.high/web1') && silText.includes('test silence'), silText);
  await sil.locator('button:has-text("remove")').click();
  await page.waitForURL(`${APP}/alerts`);
  check(`${D}: silence removed`, await page.locator('.silence:not(.ended)').count() === 0);
  // an ended silence keeps full opacity and greys its words instead (a removed one is not listed,
  // so a stand-in row is checked).
  const ended = await page.evaluate(() => {
    const e = document.createElement('div');
    e.className = 'silence ended'; e.innerHTML = '<span class="m">x</span><div class="d">ended</div>';
    document.querySelector('.stage').appendChild(e);
    const muted = getComputedStyle(document.documentElement).getPropertyValue('--ink-2').trim();
    const m = document.createElement('i'); m.style.color = muted; document.body.appendChild(m);
    const want = getComputedStyle(m).color; m.remove();
    const r = { op: getComputedStyle(e).opacity, color: getComputedStyle(e.querySelector('.m')).color, want };
    e.remove();
    return r;
  });
  check(`${D}: an ended silence is muted, not faded`, !!ended && ended.op === '1' && ended.color === ended.want, JSON.stringify(ended));

  // the ack already happened from the entity page; /alerts stays the
  // silence admin page and carries no primary
  check(`${D}: alert acknowledged on /alerts`, await page.locator('.alert-item .acked-line').count() === 1);
  check(`${D}: no primary on /alerts`, await page.locator('.btn.primary').count() === 0);
  await page.screenshot({ path: `${SHOTS}/desktop-alerts.png` });

  await ensureResolved();

  // API shape
  const snap = await snapshot();
  check(`${D}: snapshot has both entities`,
    snap.entities.map((e) => e.entity.name).sort().join(',') === 'scorer,web1');
  check(`${D}: metrics backend healthy in snapshot`,
    snap.backends.length === 1 && snap.backends[0].status === 'ok' && snap.backends[0].sample_age_secs < 600);
  check(`${D}: snapshot alert state no longer active`, !('host.temp.high/web1' in snap.alert_states));
  check(`${D}: snapshot feed non-empty`, snap.feed.length >= 2);
  const hz = await fetch(`${APP}/healthz`);
  check(`${D}: healthz ok`, hz.status === 200 && (await hz.text()).startsWith('ok release='));

  // uPlot is gone and the static payload stays under budget.
  const rUplot = await fetch(`${APP}/assets/uplot.min.js`);
  check(`${D}: uplot assets removed`, rUplot.status === 404);
  // What the default look (Paper) loads; another look's fonts download only with it on (13 Dec).
  const assetPaths = ['/assets/plain.css', '/assets/app.css', '/assets/app.js', '/assets/theme.js', '/assets/shell.js',
    '/assets/fonts/instrument-sans-latin.woff2', '/assets/fonts/jetbrains-mono-latin.woff2'];
  for (const gone of ['/assets/fonts.css', '/assets/fonts/ibmplexsans-var.woff2']) {
    check(`${D}: ${gone} removed`, (await fetch(APP + gone)).status === 404);
  }
  let payload = 0;
  for (const u of assetPaths) {
    const r = await fetch(APP + u);
    payload += Number(r.headers.get('content-length') || 0);
  }
  // the built-in look's budget, as tests/budget.sh; a theme kit's size is the kit's.
  check(`${D}: static payload ≤ 200 KB`, payload <= 200 * 1024, `${(payload / 1024).toFixed(1)} KB`);

  await checkPins(page, D);
  check(`${D}: no uncaught page errors`, errs.length === 0, errs.join(' | '));
  await ctx.close();
}

/* ---------------- backend outage ---------------- */
/*
 * Runs last: it stops the fake backend for real. The synthetic
 * curlew_backend_stale rule must page (recorded by push_catcher) while
 * the home banner and the /alerts page agree that the backend is down.
 */
/* docs/SLO_RATIO.md §5: scorer's ratio SLO (tests/fixtures/modules-ui) against the fake's
   evaluated PromQL. A 10 % error burst that has run 2 h breaches the fast pair (burn 20 > 14.4 at 1 h and
   5 m): the SLO's one alert fires at its severity, with a number in its sentence. A scrape gap (no samples
   for 400 s: the 5 m window is empty, inside the 10 m stale grace) holds it. Once the burst is 7 h old every
   short window is clean and it resolves. */
async function runRatioSlo() {
  const R = 'ratio slo';
  const KEY = 'curlew.slo.scorer.availability/scorer';
  const st = async () => (await snapshot()).alert_states[KEY] || {};
  const fake = async (q) => { const r = await fetch(`${FAKE}/fake/${q}`); if (!r.ok) throw new Error(`fake ${q} ${r.status}`); };
  try {
    check(`${R}: quiet at the steady burn`, !(await st()).state, (await st()).state);
    await fake('errors?share=0.1&from=7200');
    await pollUntil(async () => (await st()).state === 'firing', 240000, 'ratio SLO firing');
    const v = await st();
    check(`${R}: fires at the SLO's severity`, v.severity === 'page', v.severity);
    check(`${R}: its sentence has a number`, /\d/.test(v.summary || ''), v.summary);
    await fake('scrape?down=1&from=400');
    await new Promise((r) => setTimeout(r, 30000));
    const g = await st();
    check(`${R}: a data gap holds it`, g.state === 'firing', g.state || 'absent');
    await fake('scrape?down=0');
    await fake('errors?share=0.1&from=28800&to=25200');
    await pollUntil(async () => !(await st()).state, 120000, 'ratio SLO resolved');
    check(`${R}: resolves once every short window is clean`, true);
  } catch (e) {
    check(`${R}: ${e.message}`, false);
  } finally {
    await fake('scrape?down=0').catch(() => {});
    await fake('errors').catch(() => {});
  }
}

async function runOutage(browser) {
  const D = 'outage';
  const ctx = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const page = await ctx.newPage();

  // banner absent while the backend is healthy
  const home0 = await (await fetch(`${APP}/`)).text();
  check(`${D}: no banner while healthy`, !home0.includes('Metrics backend unreachable'));

  // kill the fake backend
  const stop = await fetch(`${FAKE}/fake/stop`);
  check(`${D}: fake backend stopped`, stop.ok);

  // for=30s at a 5s cadence: the alert fires ~35s after the outage
  await pollUntil(async () => {
    const snap = await snapshot();
    const st = snap.alert_states['curlew_backend_stale/backend'];
    return st && st.state === 'firing';
  }, 90000, 'curlew_backend_stale firing');

  const snap = await snapshot();
  const view = snap.alert_states['curlew_backend_stale/backend'];
  check(`${D}: backend status down in snapshot`, snap.backends[0].status === 'down');
  check(`${D}: backend_stale alert firing`, view.state === 'firing');
  check(`${D}: alert narration is a sentence with a limit`, /stale|unreachable/.test(view.summary), view.summary);

  // the banner and the alert agree
  await page.goto(`${APP}/`);
  // home is now an entity stage, so the entity's own stale banner
  // follows the backend banner; read the first (the backend one).
  const banner = await page.locator('.banner').first().textContent().catch(() => '');
  check(`${D}: home banner says unreachable`, /Metrics backend unreachable/.test(banner || ''), banner || '(no banner)');
  await page.screenshot({ path: `${SHOTS}/desktop-outage.png` });

  await page.goto(`${APP}/alerts`);
  const alertsText = await page.locator('body').textContent();
  const ackForms = await page.locator('form[action*="curlew_backend_stale"]').count();
  check(`${D}: /alerts lists curlew_backend_stale`, ackForms >= 1, 'no ack form for the rule');
  check(`${D}: /alerts shows the firing narration`, alertsText.includes('unreachable'));

  // the page actually went out (recorded, not just intended)
  const rec = await (await fetch(`${PUSH}/received`)).json();
  const pagePost = rec.find((r) => r.body.includes('unreachable'));
  check(`${D}: Pushover page delivered`, !!pagePost, `got ${rec.length} post(s)`);
  check(`${D}: page is high-priority`, pagePost && pagePost.body.includes('priority=2'));

  await ctx.close();
}

/* the smallest phone we design for. Nothing may
   scroll sideways at 360 px, and the header and feed must fit. */
async function runNarrow(browser) {
  const N = 'narrow 360';
  console.log('\n== narrow 360x740');
  const ctx = await browser.newContext({ viewport: { width: 360, height: 740 }, deviceScaleFactor: 2 });
  const page = await ctx.newPage();
  for (const url of ['/', '/entity/web1', '/entity/scorer', '/alerts']) {
    await page.goto(APP + url);
    await page.waitForTimeout(200);
    const w = await page.evaluate(() => document.documentElement.scrollWidth);
    check(`${N}: ${url} has no horizontal scroll`, w <= 360, `scrollWidth=${w}`);
  }
  await page.goto(APP + "/");
  await page.screenshot({ path: `${SHOTS}/narrow-home.png` });
  await ctx.close();

  // the page follows the phone's text size (rem, the text-scale meta). At 200 % (the root size a phone's
  // largest setting gives) nothing scrolls sideways and no text runs past the screen's edge.
  const big = await browser.newContext({ viewport: { width: 360, height: 740 } });
  const bp = await big.newPage();
  for (const url of ['/', '/entity/web1', '/entity/scorer', '/alerts', '/catalog']) {
    await bp.goto(APP + url);
    // Keep the page CSP in force while simulating large text.
    await bp.evaluate(() => { document.documentElement.style.fontSize = '200%'; });
    await bp.waitForTimeout(300);
    const r = await bp.evaluate(() => {
      const W = document.documentElement.clientWidth, out = [];
      for (const e of document.querySelectorAll('body *')) {
        if (e.children.length || !(e.textContent || '').trim() || !e.getClientRects().length) continue;
        // a sideways scroller (the view tabs) is meant to run past the edge
        let sc = false; for (let p = e.parentElement; p && !sc; p = p.parentElement) sc = /auto|scroll/.test(getComputedStyle(p).overflowX);
        if (sc) continue;
        if (e.getBoundingClientRect().right > W + 1 && getComputedStyle(e).position !== 'fixed') out.push(e.tagName + ' ' + e.textContent.trim().slice(0, 30));
      }
      return { meta: !!document.querySelector('meta[name="text-scale"][content="scale"]'), root: getComputedStyle(document.documentElement).fontSize,
               w: document.documentElement.scrollWidth, out: out.slice(0, 3) };
    });
    check(`${N}: ${url} uses double-size text`, r.root === '32px', r.root);
    check(`${N}: ${url} at 200 % text (${r.root}) has no horizontal scroll`, r.w <= 360, `scrollWidth=${r.w}`);
    check(`${N}: ${url} at 200 % text keeps its text on screen`, r.out.length === 0, r.out.join(' | '));
    if (url === '/') check(`${N}: the page asks to follow the phone's text size`, r.meta);
    if (url === '/') {
      const fs = await bp.evaluate(() => [...document.querySelectorAll('.phonelink')].map(e => parseFloat(getComputedStyle(e).fontSize)));
      check(`${N}: the feed's small links grow with the text`, fs.length > 0 && fs.every(v => v >= 26), JSON.stringify(fs));
    }
  }
  await bp.screenshot({ path: `${SHOTS}/narrow-text-200.png` });
  await big.close();
}

/* ---------------- main ---------------- */

(async () => {
  require('fs').mkdirSync(SHOTS, { recursive: true });

  // CHROMIUM_PATH: use a system Chromium when Playwright's bundled shell
  // cannot run here (missing shared libraries); run.sh sets it.
  const executablePath = (ENGINE === 'chromium' && process.env.CHROMIUM_PATH) || undefined;
  console.log(`browser: ${executablePath || `playwright bundled ${ENGINE}`}`);
  const browser = await pw[ENGINE].launch({ headless: true, executablePath });
  try {
    await runMobile(browser);
    await runDesktop(browser);
    await runNarrow(browser);
    await runRatioSlo();
    await runOutage(browser);
  } finally {
    await browser.close();
  }

  console.log(`\n${passed} passed, ${failed} failed`);
  if (failures.length) {
    console.log('failures:');
    for (const f of failures) console.log('  - ' + f);
  }
  process.exit(failed ? 1 : 0);
})().catch((e) => {
  console.error('suite error:', e);
  process.exit(1);
});
