'use strict';

const $ = id => document.getElementById(id);
const number = (value, digits = 0) => value.toLocaleString('en-US', {
  minimumFractionDigits: digits, maximumFractionDigits: digits
});
const mib = (bytes, digits = 2) => bytes === 0 ? '0 B' : `${number(bytes / 1048576, digits)} MiB`;
const escapeText = value => String(value).replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;');
const pressed = (button, active) => button.setAttribute('aria-pressed', active);

function median(values) {
  values.sort((a, b) => a - b);
  const mid = Math.floor(values.length / 2);
  return values.length % 2 ? values[mid] : (values[mid - 1] + values[mid]) / 2;
}

function table(headers, rows) {
  return `<table><thead><tr>${headers.map(h => `<th>${h}</th>`).join('')}</tr></thead>
    <tbody>${rows.map(row => `<tr>${row.map((cell, i) =>
      `<td data-label="${headers[i]}">${escapeText(cell)}</td>`).join('')}</tr>`).join('')}</tbody></table>`;
}

function player(button, last, read, show, delay) {
  let timer;
  const label = button.textContent;
  function stop() {
    clearInterval(timer);
    timer = null;
    button.classList.remove('running');
    button.textContent = label;
  }
  button.onclick = () => {
    if (timer) return stop();
    if (read() < 0 || read() === last) show(0);
    button.textContent = 'Pause';
    button.classList.add('running');
    timer = setInterval(() => {
      show(read() + 1);
      if (read() === last) stop();
    }, delay);
  };
  return stop;
}

function summary({pairs, summary: s, virtax_target, keep_bytes}, debug) {
  $('intro').textContent = `A live /dev/virtax-control ABI v${pairs[0].patched.abi_version} control plane with an additive virtax_host.ko eviction-tier patch for Virtax ${virtax_target}.`;
  const zero = pairs.filter(p => p.patched.vm_a.away_bytes_peak_pressure === 0).length;
  const metrics = [
    ['Median p99 speedup', `${number(s.p99_speedup_ratio.median)}x`, `${number(s.stock_vma_p99_us.median, 2)} µs → ${number(s.patched_vma_p99_us.median, 2)} µs`],
    ['VM-A evicted', mib(s.patched_vma_away_bytes.median), `In ${zero}/${pairs.length} patched pairs. Stock median: ${mib(s.stock_vma_away_bytes.median, 1)}.`],
    ['VM-B bulk eviction', mib(s.patched_vmb_away_bytes.median, 1), `${number(s.patched_bulk_pages_per_pass.median, 2)} pages/pass · median`],
    ['Host RAM with the pin', mib(s.patched_host_in_memory_bytes.median, 1), `Held under a keep of ${mib(keep_bytes, 0)}. Stock median: ${mib(s.stock_host_in_memory_bytes.median, 1)}.`],
    ['KASAN + lockdep', debug.result, `${debug.splats} splats · ${debug.version}`]
  ];
  $('summary').innerHTML = metrics.map(([name, value, note]) =>
    `<div>${name}<b>${escapeText(value)}</b><small>${escapeText(note)}</small></div>`).join('');
}

function replay(data) {
  const {pairs, summary: s} = data;
  const modes = ['stock', 'patched'];
  const latency = (run, percentile, phase) => run.vm_a[`latency_${phase}`][`${percentile}_us`];
  const peak = run => latency(run, 'p99', 'under_pressure');
  const max = Math.max(...pairs.flatMap(p => modes.map(m => peak(p[m]))));
  const stats = p => p.patched.away_stats_delta;
  let index = -1, scale = 'log', snapshot = 'pre_probe';
  const stop = player($('playPairs'), pairs.length - 1, () => index, render, 2200);
  const labels = ['Aggregate Median', ...pairs.map(p => `Pair ${p.pair_index}`)];
  labels.forEach((label, i) => {
    const button = document.createElement('button');
    button.textContent = label;
    button.onclick = () => { stop(); render(i - 1); };
    $('choices').append(button);
  });
  $('trials').innerHTML = table(['Pair', 'Order', 'Stock p99 (µs)', 'Patched p99 (µs)', 'Speedup', 'VM-A patched away'],
    pairs.map(p => [p.pair_index, p.order, number(peak(p.stock), 2), number(peak(p.patched), 2),
      `${number(p.p99_improvement_ratio)}x`, mib(p.patched.vm_a.away_bytes_peak_pressure)]));
  for (const id of ['log', 'linear', 'pre_probe', 'post_probe']) {
    $(id).onclick = () => {
      if (id.endsWith('_probe')) snapshot = id;
      else scale = id;
      render(index);
    };
  }

  function render(next) {
    index = next;
    const pair = pairs[index];
    const read = fn => pair ? fn(pair) : median(pairs.map(fn));
    const order = pair ? pair.order : `${data.stock_first_pairs} stock first, ${data.patched_first_pairs} patched first`;
    $('order').textContent = pair ? `${order} · ${number(pair.p99_improvement_ratio)}x p99 speedup` : `Median of ${pairs.length} pairs (${order})`;
    $('stamp').textContent = `${data.kernel_release} · keep ${mib(data.keep_bytes, 0)} · ${(pair || data).generated_at}`;
    [...$('choices').children].forEach((button, i) => pressed(button, i === index + 1));
    $('trials').querySelectorAll('tbody tr').forEach((row, i) => row.classList.toggle('selected', i === index));
    for (const id of ['log', 'linear', 'pre_probe', 'post_probe']) pressed($(id), id === scale || id === snapshot);

    function column(mode, body) {
      return `<div class="${mode}"><h4>${mode === 'patched' ? 'Patched' : 'Stock'}</h4>${body}</div>`;
    }
    const log = scale === 'log';
    const ceiling = log ? 10 ** Math.ceil(Math.log10(max)) : Math.ceil(max / 1000) * 1000;
    const position = us => log ? (Math.log10(us) + 1) / (Math.log10(ceiling) + 1) * 100 : us / ceiling * 100;
    const ticks = [];
    for (let v = log ? 0.1 : 0; v <= ceiling; v = log ? v * 10 : v + 1000) ticks.push(v);
    const grid = ticks.map(v => `<i style="left:${position(v)}%"><span>${v >= 1000 ? v / 1000 + 'k' : v}</span></i>`).join('');
    const rows = ['p99', 'p50'].map(percentile => modes.map(mode => {
      const baseline = read(p => latency(p[mode], percentile, 'baseline'));
      const pressure = read(p => latency(p[mode], percentile, 'under_pressure'));
      const start = position(baseline), end = position(pressure);
      return `<div class="sample ${mode}"><span>${percentile} &nbsp;${mode === 'stock' ? 'Stock' : 'Patched'}</span>
        <div class="plot" aria-hidden="true">${grid}<div style="left:${Math.min(start,end)}%;width:${Math.abs(end-start)}%"></div>
        <em style="left:${start}%"></em><b style="left:${end}%"></b></div>
        <span>${number(baseline, 2)}</span><b>${number(pressure, 2)}</b></div>`;
    }).join('')).join('');
    $('latency').innerHTML = `<div class="sample key"><span>Run</span><div class="plot" aria-hidden="true">${grid}</div><span>Baseline</span><b>Pressure</b></div>${rows}`;
    $('memory').innerHTML = modes.map(mode => column(mode, ['vm_a', 'vm_b'].map(vm => {
      const held = read(p => p[mode][vm][snapshot].held_bytes);
      const away = read(p => p[mode][vm][snapshot].away_bytes);
      return `<div class="placement"><b>${vm === 'vm_a' ? 'VM-A' : 'VM-B'}</b><span>RAM ${mib(held)}</span><span>SSD ${mib(away)}</span></div>
        <div class="track memory"><i style="width:${100 * held / (held + away)}%"></i></div>`;
    }).join(''))).join('');
    const counters = ['evict_skips_pinned', 'evict_passes_bulk', 'pages_evicted'].map(key => [key, read(p => stats(p)[key])]);
    counters.push(['pages/pass', pair ? stats(pair).pages_evicted / stats(pair).evict_passes_bulk : s.patched_bulk_pages_per_pass.median]);
    const flags = ['dmesg_clean', 'all_assertions_passed'].map(key => [key, pair ? pair[key] : pairs.every(p => p[key])]);
    $('stats').innerHTML = [...counters, ...flags].map(([key, value]) =>
      `<div><dt>${key}</dt><dd>${typeof value === 'boolean' ? value : number(value, key === 'pages/pass' ? 2 : Number(!Number.isInteger(value)))}</dd></div>`).join('');
  }
  render(index);
  return stop;
}

function watch({events, tighten_count, evicted_during_tighten_bytes}) {
  const tick = $('tick');
  tick.max = events.length - 1;
  $('watchSummary').textContent = `${tighten_count} tighten steps evicted ${mib(evicted_during_tighten_bytes)}. Each trace spans its own recorded minimum and maximum.`;
  const x = i => 6 + 988 * i / (events.length - 1);
  const keys = ['psi_some_avg10', 'new_keep_bytes', 'in_memory_bytes', 'put_away_bytes'];
  $('chart').innerHTML = keys.map((key, k) => {
    const values = events.map(e => e[key]);
    const min = Math.min(...values), max = Math.max(...values);
    const y = v => 64 - 58 * (v - min) / (max - min || 1);
    const path = values.map((v, i) => `${i ? 'H' : 'M'}${x(i)} V${y(v)}`).join(' ').replace(' V', ' ');
    const dots = values.map((v, i) => `<circle cx="${x(i)}" cy="${y(v)}" r="4"/>`).join('');
    return `<div class="trace"><div>${key.replace('_bytes', '').replace('new_', '')}<b id="value${k}"></b></div>
      <svg viewBox="0 0 1000 70" preserveAspectRatio="none" aria-hidden="true"><path d="${path}"/>${dots}<line y2="70"/></svg></div>`;
  }).join('');
  function show(i) {
    tick.value = i;
    const event = events[i];
    $('position').textContent = `${i + 1}/${events.length}`;
    $('event').textContent = `Tick ${i + 1} · ${event.action}`;
    tick.setAttribute('aria-valuetext', $('event').textContent);
    $('time').textContent = new Date(event.timestamp_ms).toISOString();
    $('reason').textContent = event.reason;
    $('raw').textContent = JSON.stringify(event, null, 2);
    keys.forEach((key, k) => {
      $('value' + k).textContent = k ? mib(event[key]) : `${number(event[key], 2)}%`;
    });
    $('chart').querySelectorAll('line').forEach(line => line.setAttribute('transform', `translate(${x(i)} 0)`));
  }
  const stop = player($('playWatch'), events.length - 1, () => tick.valueAsNumber, show, 1000);
  tick.oninput = () => { stop(); show(tick.valueAsNumber); };
  show(0);
  return stop;
}

function audit(proof) {
  const keep = proof.proof_1_zero_drain_keep;
  const {top_summary: {regions, layers}, reconciliation: r, audit_drain_check: check} = proof.proof_2_cow_attribution_and_audit;
  const shared = layers.find(l => l.is_shared);
  $('delta').textContent = `The frozen Point layer contributes ${mib(shared.total_bytes)} once (refcount: ${shared.refcount}). Deduplicated total: ${number(r.dedup_holds_bytes)} B. Delta against HELD(12): ${number(r.holds_vs_kernel_delta_bytes)} B.`;
  $('regions').innerHTML = `<h3>${regions.length} regions</h3>` + table(['Region', 'Unique', 'Shared portion'],
    regions.map(v => [v.region, mib(v.unique_bytes), mib(v.proportional_shared_bytes)]));
  $('layers').innerHTML = `<h3>${layers.length} deduplicated layers</h3>` + table(['Layer suffix', 'Regions', 'Refcount', 'Total'],
    layers.map(l => [l.layer.split('.').pop(), l.regions.join(', '), l.refcount, mib(l.total_bytes)]));
  $('layers').querySelectorAll('tbody tr').forEach((row, i) => row.classList.toggle('selected', layers[i].is_shared));
  $('audit').textContent = `Before cleanup: ${check.blocker_count} blockers (exit ${check.exit_code}). After cleanup: ${proof.cleanup.blocker_count} blockers (exit ${proof.cleanup.audit_exit_code}).`;
  const calls = Object.values(keep.keep_calls).map(c => `${mib(c.keeping_bytes, 0)} in ${number(c.latency_us)} µs`);
  $('keep').textContent = `${calls.join(' → ')}. VMM PIDs unchanged: ${keep.vmm_pids_unchanged}. Zero restarts: ${keep.zero_restarts}. Zero EBUSY: ${keep.zero_ebusy}.`;
}

function logs(debug, live) {
  const files = [debug, live].map(text => text.replace(/\x1b(?:\[[0-?]*[ -/]*[@-~]|c)/g, '').replace(/\r/g, ''));
  function result(text) {
    const [, total] = text.match(/running (\d+) tests/);
    const [, passed] = text.match(/test result: ok\. (\d+) passed; 0 failed/);
    return `${passed}/${total} pass`;
  }
  const clean = 'awayctl-kasan: kernel error lines: 0';
  const markers = /KernelAddressSanitizer initialized|Lock dependency validator|\d+ passed; \d+ failed|^awayctl-kasan: /;
  const faults = /\bBUG:|WARNING:|possible circular locking dependency|inconsistent lock state|sleeping function called from invalid context|Oops:|Kernel panic|Call Trace:/gi;
  const splats = (debug.match(faults) || []).length;
  const version = debug.match(/Linux version (\S+)/)[1];
  if (!['KernelAddressSanitizer initialized', 'Lock dependency validator', clean].every(m => debug.includes(m))) {
    throw new Error('Missing debug kernel markers');
  }
  $('checks').textContent = `Linux ${version} · KASAN + lockdep: ${result(debug)}, ${splats} splats. Live integration tests: ${result(live)}.`;
  function filter() {
    const query = $('filter').value.toLowerCase();
    const lines = files[$('source').selectedIndex].split('\n').filter(line =>
      line.toLowerCase().includes(query) && (!$('markers').checked || markers.test(line)));
    $('download').href = `./results/${$('source').value}`;
    $('matches').textContent = `${lines.length} lines`;
    $('lines').innerHTML = lines.length ? lines.map(line => markers.test(line) ? `<mark>${escapeText(line)}</mark>` : escapeText(line)).join('\n') : 'No matching lines. Clear the filters to see the full log.';
    $('lines').scrollTop = 0;
  }
  for (const id of ['filter', 'source', 'markers']) $(id).oninput = filter;
  filter();
  return {version, splats, result: result(debug)};
}

async function load(file) {
  const response = await fetch(`./results/${file}`);
  if (!response.ok) throw new Error(`${file}: HTTP ${response.status}`);
  return file.endsWith('.json') ? response.json() : response.text();
}

async function start() {
  const [data, proof, debug, live] = await Promise.all(['proof_ab_paired.json', 'proof.json', 'kasan_lockdep.log', 'kernel_tests.log'].map(load));
  summary(data, logs(debug, live));
  const stopPairs = replay(data);
  const stopWatch = watch(proof.proof_3_watch_hysteresis);
  audit(proof);
  function navigate() {
    stopPairs();
    stopWatch();
    const links = [...$('views').children];
    const active = links.find(link => link.hash === location.hash) || links[0];
    links.forEach(link => {
      $(link.hash.slice(1)).hidden = link !== active;
      link.setAttribute('aria-current', link === active ? 'page' : 'false');
    });
  }
  window.onhashchange = navigate;
  navigate();
  document.querySelector('main').hidden = false;
}

start().catch(error => {
  $('intro').textContent = `Cannot load the recordings. Check the results directory and reload. ${error.message}`;
});