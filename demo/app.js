'use strict';

const $ = id => document.getElementById(id);
const BLUE = '#5b8cff', ORANGE = '#ff6b35', WHITE = '#f4f4f1';
const still = matchMedia('(prefers-reduced-motion: reduce)');
const clamp = (x, low = 0, high = 1) => Math.min(high, Math.max(low, x));
const number = (value, digits = 0) => value.toLocaleString('en-US', {minimumFractionDigits: digits, maximumFractionDigits: digits});
const mib = (bytes, digits = 1) => bytes === 0 ? '0 B' : `${number(bytes / 1048576, digits)} MiB`;
const escapeText = value => String(value).replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;');

function median(values) {
  const sorted = [...values].sort((a, b) => a - b), mid = Math.floor(sorted.length / 2);
  return sorted.length % 2 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
}
function random(seed) {
  return () => {
    seed = (seed + 0x6D2B79F5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}
// A canvas as sharp as the screen, drawn in CSS pixels.
function surface(canvas, width, height) {
  const ratio = Math.min(devicePixelRatio || 1, 3);
  canvas.width = Math.round(width * ratio);
  canvas.height = Math.round(height * ratio);
  canvas.style.height = `${height}px`;
  const c = canvas.getContext('2d');
  c.setTransform(ratio, 0, 0, ratio, 0, 0);
  return c;
}
// One cell: 1 dot, 2 cross, 3 ring, 4 box with a diagonal, 5 solid with a pip, 6 solid.
function cell(c, kind, x, y, size, color, pip = '#000') {
  const gap = size * .1, s = size - 2 * gap;
  x += gap; y += gap;
  c.fillStyle = c.strokeStyle = color;
  c.lineWidth = Math.max(1, size * .075);
  if (kind === 1) c.fillRect(x + s * .4, y + s * .4, s * .2, s * .2);
  else if (kind === 3) { c.beginPath(); c.arc(x + s / 2, y + s / 2, s * .32, 0, 7); c.stroke(); }
  else if (kind === 2 || kind === 4) {
    const in_ = kind === 2 ? s * .2 : c.lineWidth / 2;
    if (kind === 4) c.strokeRect(x + in_, y + in_, s - 2 * in_, s - 2 * in_);
    c.beginPath(); c.moveTo(x + in_, y + s - in_); c.lineTo(x + s - in_, y + in_);
    if (kind === 2) { c.moveTo(x + in_, y + in_); c.lineTo(x + s - in_, y + s - in_); }
    c.stroke();
  } else {
    c.fillRect(x, y, s, s);
    if (kind === 5) { c.fillStyle = pip; c.fillRect(x + s * .36, y + s * .36, s * .28, s * .28); }
  }
}

// The two VMs of the benchmark. It warms VM-A, lowers keep to 256 MiB, then lets VM-B write.
const CELL = 4 * 1048576, COLS = 32, RAM_ROWS = 6, SSD_ROWS = 13, START = .9, LENGTH = 5.2;
function story(place, pinned) {
  const r = random(pinned ? 11 : 7), cells = [], ram = [];
  const enter = (who, t, slot) => { const page = {who, t, moves: [{t, ram: true, slot}]}; cells.push(page); ram[slot] = page; };
  for (let i = 0; i < place.a.ram + place.a.ssd; i++) enter('a', -9, i);
  const arrivals = place.b.ram + place.b.ssd, gone = {a: place.a.ssd, b: place.b.ssd}, total = gone.a + gone.b;
  let evicted = 0;
  for (let k = 1; k <= arrivals; k++) {
    const t = START + LENGTH * k / arrivals;
    enter('b', t, ram.length);
    const due = pinned ? Math.max(0, k - place.b.ram) : Math.round(total * Math.pow(k / arrivals, .92));
    while (evicted < due) {
      const here = who => gone[who] > 0 ? ram.flatMap((p, i) => p.who === who && p.t < t - .05 ? [i] : []) : [];
      let from = here(r() < .62 ? 'a' : 'b');
      if (!from.length) from = [...here('a'), ...here('b')];
      if (!from.length) break;
      const slot = from[Math.floor(r() * from.length)], page = ram[slot], last = ram.pop();
      page.moves.push({t, ram: false, slot: evicted++});
      gone[page.who]--;
      if (last !== page) { ram[slot] = last; last.moves.push({t: t + .08, ram: true, slot}); }
    }
  }
  for (const page of cells) if (page.who === 'b' && gone.b > 0 && evicted < total && page.moves.at(-1).ram) { // the last few still in flight
    page.moves.push({t: START + LENGTH + .1, ram: false, slot: evicted++}); gone.b--;
  }
  return cells;
}

function machine(data) {
  const {pairs, summary: s} = data, canvas = $('pages');
  const mid = (mode, vm, key) => median(pairs.map(p => p[mode][vm].pre_probe[key]));
  const modes = {};
  for (const mode of ['stock', 'patched']) {
    const at = vm => ({ram: Math.round(mid(mode, vm, 'held_bytes') / CELL), ssd: Math.round(mid(mode, vm, 'away_bytes') / CELL)});
    const place = {a: at('vm_a'), b: at('vm_b')};
    modes[mode] = {place, cells: story(place, mode === 'patched'), p99: s[`${mode}_vma_p99_us`].median, host: s[`${mode}_host_in_memory_bytes`].median,
      a: {ram: mid(mode, 'vm_a', 'held_bytes'), ssd: mid(mode, 'vm_a', 'away_bytes')}, base: median(pairs.map(p => p[mode].vm_a.latency_baseline.p99_us))};
  }
  let mode = 'stock', time = 0, last = 0, frame = 0, next = 0, c, width, size, ramTop, ssdTop;
  const END = START + LENGTH + .7;

  function lay() {
    width = canvas.parentElement.clientWidth;
    size = width / COLS;
    ramTop = 34; ssdTop = ramTop + RAM_ROWS * size + 40;
    c = surface(canvas, width, ssdTop + SSD_ROWS * size);
    draw();
  }
  function draw() {
    const m = modes[mode], pinned = mode === 'patched';
    c.clearRect(0, 0, width, 9999);
    const spot = move => [move.slot % COLS * size, (move.ram ? ramTop : ssdTop) + Math.floor(move.slot / COLS) * size];
    for (let i = 0; i < RAM_ROWS * COLS; i++) cell(c, 1, ...spot({ram: true, slot: i}), size, '#55575e');
    for (let i = 0; i < SSD_ROWS * COLS; i++) cell(c, 1, ...spot({ram: false, slot: i}), size, '#43454b');
    const flying = [];
    let inRam = 0;
    for (const page of m.cells) {
      if (page.t > time) continue;
      let i = page.moves.length - 1;
      while (page.moves[i].t > time) i--;
      const move = page.moves[i], q = i ? clamp((time - move.t) / (move.ram ? .2 : .45)) : 1;
      const color = page.who === 'a' ? BLUE : ORANGE;
      if (move.ram) inRam++;
      const [x, y] = spot(move);
      if (q === 1) {
        c.globalAlpha = move.ram ? 1 : .72;
        cell(c, page.who === 'a' ? 5 : time - page.t < .12 ? 3 : 4, x, y, size, color, pinned && page.who === 'a' ? '#fff' : '#000');
      } else {
        const [fx, fy] = spot(page.moves[i - 1]), e = q * q * (3 - 2 * q);
        flying.push([fx + (x - fx) * e, fy + (y - fy) * e, move.ram ? color : q < .25 ? WHITE : color]);
      }
    }
    c.globalAlpha = 1;
    for (const [x, y, color] of flying) cell(c, 6, x, y, size, color);
    // keep: two rows of 32 cells are 256 MiB
    const line = ramTop + 2 * size, drop = clamp((time - .35) / .45), y = ramTop - 3 + (line - ramTop + 3) * drop * drop * (3 - 2 * drop);
    c.fillStyle = WHITE; c.fillRect(0, y - 1, width, 2);
    const small = width < 480, px = small ? 12 : 14;
    c.font = `700 ${px}px Mono, monospace`; c.textBaseline = 'alphabetic';
    const text = (label, x, y, color, align = 'left') => { c.textAlign = align; c.fillStyle = color; c.fillText(label, x, y); };
    text('RAM', 0, 20, WHITE); text('VM-A, important', small ? 38 : 50, 20, BLUE); text('VM-B, noisy', small ? 162 : 200, 20, ORANGE);
    if (drop < 1) text('no limit yet', width, 20, WHITE, 'right');
    else { const tag = 'limit: 256 MiB', w = c.measureText(tag).width + 12; c.fillStyle = WHITE; c.fillRect(width - w, y - (small ? 9 : 11), w, small ? 18 : 22); text(tag, width - 6, y + 5, '#0b0c0e', 'right'); }
    text('SSD', 0, ssdTop - 12, WHITE);
  }
  function tell() {
    const m = modes[mode], done = time >= END, wait = '...';
    const rows = [['VM-A in RAM', done ? mib(m.a.ram) : wait, 'is-a'], ['VM-A on SSD', done ? mib(m.a.ssd) : wait, done && m.a.ssd ? 'is-b' : 'is-a'],
      ['VM-A p99 latency', done ? `${number(m.p99, m.p99 < 10 ? 2 : 0)} µs` : `${number(m.base, 2)} µs`, done && m.p99 > 10 ? 'is-b' : 'is-a'], ['RAM the server holds', done ? mib(m.host) : wait, '']];
    $('readout').innerHTML = rows.map(([name, value, kind]) => `<div><dt>${name}</dt><dd class="${kind}">${value}</dd></div>`).join('');
    canvas.setAttribute('aria-label', `One cell for every 4 MiB. ${mode === 'patched' ? 'With VM-A pinned' : 'On stock Virtax'}, VM-A ends with ${mib(m.a.ram)} in RAM and ${mib(m.a.ssd)} on SSD.`);
  }
  function step(now) {
    time += Math.min(.05, (now - last) / 1000);
    last = now;
    draw();
    if (time < END) frame = requestAnimationFrame(step);
    else { time = 99; tell(); if (next) { next = 0; setTimeout(() => mode === 'stock' && !touched && play('patched'), 2600); } }
  }
  let touched = false;
  function play(which) {
    cancelAnimationFrame(frame);
    mode = which;
    for (const id of ['stock', 'patched']) $(id).setAttribute('aria-pressed', id === mode);
    time = still.matches ? 99 : 0;
    tell();
    if (still.matches) return draw();
    last = performance.now();
    frame = requestAnimationFrame(step);
  }
  for (const id of ['stock', 'patched']) $(id).onclick = () => { touched = true; play(id); };
  $('again').onclick = () => { touched = true; play(mode); };
  new ResizeObserver(() => canvas.parentElement.clientWidth !== width && lay()).observe(canvas.parentElement);
  lay();
  next = 1;
  play(still.matches ? 'patched' : 'stock');
}

// A number built of the same cells.
function figure(canvas, text, color) {
  const width = canvas.clientWidth, size = Math.max(4, Math.round(width / 74)), rows = 25, columns = Math.floor(width / size);
  const probe = new OffscreenCanvas(columns, rows), p = probe.getContext('2d', {willReadFrequently: true});
  let px = 24;
  do { p.font = `700 ${px}px Sans, sans-serif`; } while (p.measureText(text).width > columns - 1 && px-- > 8);
  p.fillText(text, 0, 20);
  const alpha = p.getImageData(0, 0, columns, rows).data, c = surface(canvas, width, rows * size);
  for (let y = 0; y < rows; y++) for (let x = 0; x < columns; x++) {
    const a = alpha[(y * columns + x) * 4 + 3] / 255;
    if (a > .14) cell(c, a > .82 ? 6 : a > .55 ? 4 : a > .3 ? 2 : 1, x * size, y * size, size, color);
  }
}

function results(data, equal, redis) {
  const {pairs, summary: s} = data, peak = p => p.vm_a.latency_under_pressure.p99_us, base = p => p.vm_a.latency_baseline.p99_us;
  $('versus').innerHTML = [['stock', `Stock Virtax ${data.virtax_target}`], ['patched', 'VM-A pinned with awayctl']].map(([mode, name]) => {
    const us = s[`${mode}_vma_p99_us`].median, text = `${number(us, us < 10 ? 2 : 0)} µs`;
    return `<div><h3>${name}</h3><canvas role="img" aria-label="${text}" data-text="${text}" data-color="${mode === 'stock' ? '#b23a0c' : '#1744c2'}"></canvas><p>p99 memory latency. ${mib(s[`${mode}_vma_away_bytes`].median)} of VM-A was pushed to SSD.</p></div>`;
  }).join('');
  const paint = () => document.querySelectorAll('.versus canvas').forEach(el => figure(el, el.dataset.text, el.dataset.color));

  let chosen = -1;
  const choices = ['Median', ...pairs.map(p => p.pair_index)];
  $('choices').innerHTML = choices.map((label, i) => `<button${i ? ` aria-label="Pair ${label}"` : ''}>${label}</button>`).join('');
  [...$('choices').children].forEach((button, i) => { button.onclick = () => { chosen = i - 1; show(); }; });

  function chart() {
    const width = $('chart').clientWidth, narrow = width < 620, left = narrow ? 0 : 150, right = 12, row = narrow ? 74 : 58, top = narrow ? 34 : 14;
    const all = pairs.flatMap(p => [peak(p.stock), peak(p.patched)]), high = Math.ceil(Math.log10(Math.max(...all))), low = -1;
    const x = us => left + 8 + (Math.log10(us) - low) / (high - low) * (width - left - right - 8);
    const height = top + 2 * row + 30;
    let svg = '';
    for (let e = low; e <= high; e++) svg += `<line x1="${x(10 ** e)}" x2="${x(10 ** e)}" y1="${top - 6}" y2="${top + 2 * row - 8}" stroke="#c3c3bd"/><text x="${x(10 ** e)}" y="${height - 8}" text-anchor="${e === high ? 'end' : e === low ? 'start' : 'middle'}">${e < 0 ? .1 : e > 2 ? `${10 ** (e - 3)}k` : 10 ** e}${e === high && !narrow ? ' µs' : ''}</text>`;
    ['stock', 'patched'].forEach((mode, i) => {
      const y = top + i * row + row / 2 - 4, color = mode === 'stock' ? '#b23a0c' : '#1744c2';
      svg += `<text class="name" x="0" y="${narrow ? y - 20 : y + 5}">${mode === 'stock' ? 'Stock' : 'VM-A pinned'}</text>`;
      const order = pairs.map((p, k) => k).sort((a, b) => (a === chosen) - (b === chosen));
      for (const k of order) {
        const on = k === chosen, off = chosen >= 0 && !on, r = on ? 12 : 9, cx = x(peak(pairs[k][mode]));
        if (on) svg += `<line x1="${x(base(pairs[k][mode]))}" x2="${cx}" y1="${y}" y2="${y}" stroke="${color}" stroke-width="4"/>`;
        svg += `<rect x="${cx - r}" y="${y - r}" width="${2 * r}" height="${2 * r}" fill="${color}" fill-opacity="${off ? .25 : on ? 1 : .55}" stroke="${off ? 'none' : color}" stroke-width="2"><title>Pair ${k + 1}: ${number(peak(pairs[k][mode]), 2)} µs</title></rect>`;
      }
      if (chosen < 0) { const m = x(median(pairs.map(p => peak(p[mode])))); svg += `<line x1="${m}" x2="${m}" y1="${y - 19}" y2="${y + 19}" stroke="#0b0c0e" stroke-width="4"/>`; }
    });
    $('chart').innerHTML = `<svg viewBox="0 0 ${width} ${height}" role="img" aria-label="p99 latency of VM-A in six pairs, on a logarithmic scale. Stock ${number(s.stock_vma_p99_us.min)} to ${number(s.stock_vma_p99_us.max)} µs, pinned ${number(s.patched_vma_p99_us.min, 2)} to ${number(s.patched_vma_p99_us.max, 2)} µs.">${svg}</svg>`;
  }
  function show() {
    const pair = pairs[chosen], read = fn => pair ? fn(pair) : median(pairs.map(fn));
    [...$('choices').children].forEach((button, i) => button.setAttribute('aria-pressed', i === chosen + 1));
    const cells = [
      [`${number(read(p => p.p99_improvement_ratio))}x`, pair ? `faster in this pair, ${pair.order.replace('_', ' ')}` : `faster, median of ${pairs.length} pairs`],
      [`${number(pair ? peak(pair.stock) : s.stock_vma_p99_us.median, 2)} µs`, 'stock p99 under pressure'],
      [`${number(pair ? peak(pair.patched) : s.patched_vma_p99_us.median, 2)} µs`, 'pinned p99 under pressure'],
      [mib(read(p => p.patched.vm_b.away_bytes_peak_pressure)), 'of the noisy VM on SSD instead']];
    $('pair').innerHTML = cells.map(([value, note]) => `<div><b>${value}</b><span>${note}</span></div>`).join('');
    chart();
  }
  $('cost').textContent = `Pinning is not free. The pinned VM keeps its memory, so the server held ${mib(s.patched_host_in_memory_bytes.median, 0)} instead of ${mib(s.stock_host_in_memory_bytes.median, 0)} under the same ${mib(data.keep_bytes, 0)} limit.`;
  const e = equal.summary;
  $('guard').textContent = `With a ${mib(equal.keep_bytes, 0)} limit the VM fits, and the server holds the same memory every time. There stock reached ${number(e.stock_vma_p99_us.median)} µs, awayctl guard without the patch ${number(e.guard_vma_p99_us.median)} µs, and a pin ${number(e.patched_vma_p99_us.median, 2)} µs. Guarding took ${number(e.guard_cpu_percent_of_one.median)}% of one CPU.`;
  const [stock, guarded, pinned] = ['stock', 'guard', 'patched'].map(arm => number(redis.summary[`${arm}_requests_per_second`].median));
  $('redis').textContent = `With a Redis server in that VM and the same neighbor, it answered ${stock} requests a second on stock Virtax, ${guarded} with awayctl guard, and ${pinned} with a pin.`;
  $('stamp').textContent = `Linux ${data.kernel_release}, ${data.generated_at.slice(0, 10)}`;
  let seen = 0;
  new ResizeObserver(() => { const w = $('chart').clientWidth; if (w !== seen) { seen = w; paint(); chart(); } }).observe($('chart'));
  paint();
  show();
}

function table(headers, rows, shared = () => false) {
  return `<table><thead><tr>${headers.map(h => `<th>${h}</th>`).join('')}</tr></thead><tbody>${rows.map((row, i) =>
    `<tr${shared(i) ? ' class="shared"' : ''}>${row.map(v => `<td>${escapeText(v)}</td>`).join('')}</tr>`).join('')}</tbody></table>`;
}

function watch({events, tighten_count, evicted_during_tighten_bytes}) {
  const tick = $('tick'), button = $('playWatch');
  tick.max = events.length - 1;
  $('watchSummary').textContent = `awayctl watch moves the limit by itself, from memory pressure. In this recording ${tighten_count} steps down moved ${mib(evicted_during_tighten_bytes)} to SSD. Each line runs from its own lowest to its highest value.`;
  const x = i => 6 + 988 * i / (events.length - 1);
  const rows = [['psi_some_avg10', 'Memory pressure'], ['new_keep_bytes', 'RAM limit'], ['in_memory_bytes', 'In RAM'], ['put_away_bytes', 'On SSD']];
  $('traces').innerHTML = rows.map(([key, name], k) => {
    const values = events.map(e => e[key]), low = Math.min(...values), high = Math.max(...values), y = v => 60 - 56 * (v - low) / (high - low || 1);
    return `<div class="trace"><div><span>${name}</span><b id="value${k}"></b></div><svg viewBox="0 0 1000 64" preserveAspectRatio="none" aria-hidden="true"><path d="${values.map((v, i) => `${i ? `H${x(i)} V` : `M${x(i)} `}${y(v)}`).join(' ')}"/><line y2="64"/></svg></div>`;
  }).join('');
  let timer = 0;
  const stop = () => { clearInterval(timer); timer = 0; button.textContent = 'Play'; };
  function show(i) {
    tick.value = i;
    const event = events[i];
    $('position').textContent = `${i + 1}/${events.length}`;
    $('event').textContent = `${event.action}: ${event.reason}`;
    tick.setAttribute('aria-valuetext', `Step ${i + 1}, ${event.action}`);
    $('raw').textContent = JSON.stringify(event, null, 2);
    rows.forEach(([key], k) => { $('value' + k).textContent = k ? mib(event[key]) : `${number(event[key], 2)}%`; });
    $('traces').querySelectorAll('line').forEach(line => line.setAttribute('transform', `translate(${x(i)} 0)`));
  }
  button.onclick = () => {
    if (timer) return stop();
    if (tick.valueAsNumber === events.length - 1) show(0);
    button.textContent = 'Pause';
    timer = setInterval(() => { show(tick.valueAsNumber + 1); if (tick.valueAsNumber === events.length - 1) stop(); }, 900);
  };
  tick.oninput = () => { stop(); show(tick.valueAsNumber); };
  show(0);
  return stop;
}

function shared(proof) {
  const keep = proof.proof_1_zero_drain_keep;
  const {top_summary: {regions, layers}, reconciliation: r, audit_drain_check: check} = proof.proof_2_cow_attribution_and_audit;
  const layer = layers.find(l => l.is_shared);
  $('delta').textContent = `VMs started from one snapshot share its memory. Here ${layer.refcount} VMs share ${mib(layer.total_bytes)}, which awayctl counts once. Its total differs from the kernel's own by ${number(r.holds_vs_kernel_delta_bytes)} B.`;
  $('regions').innerHTML = `<h3>${regions.length} VMs</h3>` + table(['Region', 'Its own', 'Share of the snapshot'], regions.map(v => [v.region, mib(v.unique_bytes), mib(v.proportional_shared_bytes)]));
  $('layers').innerHTML = `<h3>${layers.length} layers, each counted once</h3>` + table(['Layer', 'VMs', 'Total'], layers.map(l => [l.layer.split('.').pop(), l.refcount, mib(l.total_bytes)]), i => layers[i].is_shared);
  $('audit').textContent = `awayctl audit says whether the kernel module can be swapped: ${check.blocker_count} blockers with the VMs running, ${proof.cleanup.blocker_count} after they were removed.`;
  const calls = Object.values(keep.keep_calls).map(c => `${mib(c.keeping_bytes, 0)} in ${number(c.latency_us)} µs`);
  $('keep').textContent = `The limit was changed while the VMs ran: ${calls.join(', ')}. ${keep.vmm_pids_unchanged && keep.zero_restarts ? 'No VM restarted.' : 'A VM restarted.'}`;
}

const FILES = ['kasan_lockdep.log', 'kernel_tests.log', 'virtax_suite.log', 'eviction_cost.log'];
function logs(texts, pairs) {
  const files = texts.map(text => text.replace(/\x1b(?:\[[0-?]*[ -/]*[@-~]|c)/g, '').replace(/\r/g, ''));
  const [debug, live, suite] = files;
  const result = text => {
    const [, total] = text.match(/running (\d+) tests/), [, passed] = text.match(/test result: ok\. (\d+) passed; 0 failed/);
    return `${passed}/${total}`;
  };
  const faults = /\bBUG:|WARNING:|possible circular locking dependency|inconsistent lock state|sleeping function called from invalid context|Oops:|Kernel panic|Call Trace:/gi;
  if (!['KernelAddressSanitizer initialized', 'Lock dependency validator', 'awayctl-kasan: kernel error lines: 0'].every(m => debug.includes(m))) throw new Error('kasan_lockdep.log lacks its markers');
  const same = suite.match(/^ok ok /gm).length, differ = (suite.match(/^(?:ok FAILED|FAILED ok) /gm) || []).length;
  $('checks').innerHTML = [
    [`${pairs.filter(p => p.all_assertions_passed).length}/${pairs.length}`, 'A/B pairs pass every check'],
    [result(live), 'kernel tests of the patch pass on the server'],
    [result(debug), `pass on a debug kernel that looks for memory and locking bugs, with ${(debug.match(faults) || []).length} found`],
    [`${same}/${same + differ}`, 'of Virtax’s own memory tests end the same with the patch as without. Three of them check nothing when run on their own']
  ].map(([value, note]) => `<div><b>${value}</b><span>${note}</span></div>`).join('');
  const markers = /KernelAddressSanitizer initialized|Lock dependency validator|\d+ passed; \d+ failed|^awayctl-kasan: |^test |^ok |^== |eviction cost:|bulk batching/;
  function filter() {
    const query = $('filter').value.toLowerCase(), i = $('source').selectedIndex;
    const lines = files[i].split('\n').filter(line => line.toLowerCase().includes(query) && (!$('markers').checked || markers.test(line)));
    $('download').href = `./results/${FILES[i]}`;
    $('matches').textContent = `${number(lines.length)} lines`;
    $('lines').innerHTML = lines.length ? lines.map(line => !$('markers').checked && markers.test(line) ? `<mark>${escapeText(line)}</mark>` : escapeText(line)).join('\n') : 'No line matches. Clear the filter to see the log.';
    $('lines').scrollTop = 0;
  }
  for (const id of ['filter', 'source', 'markers']) $(id).oninput = filter;
  filter();
}

function tabs(leave) {
  const all = [...$('views').children];
  const open = (tab, focus) => {
    leave();
    for (const t of all) { const on = t === tab; t.setAttribute('aria-selected', on); t.tabIndex = on ? 0 : -1; $(t.getAttribute('aria-controls')).hidden = !on; }
    if (focus) tab.focus();
  };
  all.forEach((tab, i) => {
    tab.onclick = () => open(tab);
    tab.onkeydown = e => { const d = {ArrowRight: 1, ArrowLeft: -1}[e.key]; if (d) open(all[(i + d + all.length) % all.length], true); };
  });
  // links to the earlier version of this page
  const old = {'#logs': 't-logs', '#watch': 't-watch', '#cow': 't-cow'}[location.hash];
  open(old ? $(old) : all[0]);
  if (old) $('evidence').scrollIntoView();
}

// One band breaks into cells of the next.
function edge(canvas) {
  const width = canvas.clientWidth, height = canvas.clientWidth < 600 ? 48 : 72, size = height / 3, c = surface(canvas, width, height), r = random(5), {from, to} = canvas.dataset;
  c.fillStyle = from; c.fillRect(0, 0, width, height);
  for (let y = 0; y < 3; y++) for (let x = 0; x < width / size; x++) {
    const v = r() * .75 + y * .3, kind = v > .85 ? 7 : v > .68 ? 5 : v > .52 ? 4 : v > .4 ? 2 : v > .28 ? 1 : 0;
    if (kind === 7) { c.fillStyle = to; c.fillRect(x * size, y * size, size + .5, size + .5); } else if (kind) cell(c, kind, x * size, y * size, size, to, from);
  }
}
document.querySelectorAll('.edge').forEach(el => { let seen = 0; new ResizeObserver(() => { if (el.clientWidth !== seen) { seen = el.clientWidth; edge(el); } }).observe(el); });

$('copy').onclick = async () => {
  try { await navigator.clipboard.writeText($('commandsToCopy').textContent); $('copy').textContent = 'Copied'; }
  catch { getSelection().selectAllChildren($('commandsToCopy')); $('copy').textContent = 'Selected'; }
  setTimeout(() => { $('copy').textContent = 'Copy'; }, 1800);
};

async function load(file) {
  const response = await fetch(`./results/${file}`);
  if (!response.ok) throw new Error(`${file}: HTTP ${response.status}`);
  return file.endsWith('.json') ? response.json() : response.text();
}
async function start() {
  const [data, equal, redis, proof, ...texts] = await Promise.all(['proof_ab_paired.json', 'proof_ab_equal_ram.json', 'proof_redis.json', 'proof.json', ...FILES].map(load));
  await Promise.all(['700 20px Sans', '700 14px Mono'].map(f => document.fonts.load(f, 'µ')));
  machine(data);
  results(data, equal, redis);
  logs(texts, data.pairs);
  shared(proof);
  tabs(watch(proof.proof_3_watch_hysteresis));
  $('status').textContent = '';
}
start().catch(error => { $('status').textContent = `The recordings did not load. Reload the page, or open them on GitHub. ${error.message}`; });
