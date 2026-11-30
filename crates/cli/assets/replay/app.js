// duet replay controls, beside the relay's viewer script (duet.js), which
// draws the states this server streams at <page>/events. Recorded text
// only ever reaches the page through textContent.
'use strict';

(() => {
  const $ = (id) => document.getElementById(id);
  const base = location.pathname.replace(/\/+$/, '');
  let duration = 0;
  let at = 0;
  let playing = false;

  const clock = (secs) => {
    const s = Math.max(0, Math.floor(secs));
    const h = Math.floor(s / 3600);
    const m = Math.floor((s % 3600) / 60);
    const pad = (n) => String(n).padStart(2, '0');
    return h ? `${h}:${pad(m)}:${pad(s % 60)}` : `${m}:${pad(s % 60)}`;
  };

  // JSON only: a cross-site form cannot send it.
  const control = (body) => fetch(`${base}/control`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
    credentials: 'omit',
  }).then(refresh);

  function show() {
    $('seek').value = String(at);
    $('time').textContent = `${clock(at)} / ${clock(duration)}`;
    $('play').textContent = playing ? 'Pause' : at >= duration ? 'Replay' : 'Play';
  }

  async function refresh() {
    try {
      const status = await (await fetch(`${base}/status`, { cache: 'no-store' })).json();
      at = Number(status.t) || 0;
      playing = Boolean(status.playing);
      show();
    } catch (error) {
      // The replay stopped; duet.js says so.
    }
  }

  const seek = (t) => control({ seek: Math.max(0, Math.min(duration, t)) });

  async function start() {
    const info = await (await fetch(`${base}/info`, { cache: 'no-store' })).json();
    duration = Number(info.duration) || 0;
    document.title = `duet replay: ${info.title}`;
    $('title').textContent = info.title;
    $('seek').max = String(duration);
    for (const event of info.events) {
      const item = document.createElement('li');
      const button = document.createElement('button');
      button.type = 'button';
      button.textContent = `${clock(event.t)}  ${event.text}`;
      button.addEventListener('click', () => seek(event.t));
      item.append(button);
      $('events').append(item);
    }
    if (!info.events.length) $('events').textContent = 'None.';
    $('play').addEventListener('click', () => control(playing ? 'pause' : 'play'));
    $('seek').addEventListener('change', () => seek(Number($('seek').value)));
    $('speed').addEventListener('change', () => control({ speed: Number($('speed').value) }));
    document.addEventListener('keydown', (event) => {
      if (event.target instanceof HTMLSelectElement || event.target instanceof HTMLInputElement) return;
      if (event.key === ' ') { event.preventDefault(); $('play').click(); }
      if (event.key === 'ArrowLeft') seek(at - 5);
      if (event.key === 'ArrowRight') seek(at + 5);
    });
    refresh();
    setInterval(refresh, 500);
  }

  start();
})();
