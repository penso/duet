// tma replay page: the server renders each frame as text; this page asks
// for the frame at the playhead and shows it with textContent only.
"use strict";

const $ = (id) => document.getElementById(id);
let duration = 0;
let at = 0;
let playing = false;
let last = 0;
let pending = false;
let shown = -1;

function clock(secs) {
  const s = Math.max(0, Math.floor(secs));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const pad = (n) => String(n).padStart(2, "0");
  return h ? `${h}:${pad(m)}:${pad(s % 60)}` : `${m}:${pad(s % 60)}`;
}

async function draw() {
  if (pending || shown === at) return;
  pending = true;
  const want = at;
  try {
    const reply = await fetch(`frame?t=${encodeURIComponent(want)}`);
    if (reply.ok) {
      const frame = await reply.json();
      $("frame").textContent = frame.text;
      $("current").textContent = frame.event ? `${clock(frame.event.t)}  ${frame.event.text}` : "";
      shown = want;
    }
  } finally {
    pending = false;
  }
  if (shown !== at) draw();
}

function show() {
  $("seek").value = String(at);
  $("time").textContent = `${clock(at)} / ${clock(duration)}`;
  $("play").textContent = playing ? "Pause" : at >= duration ? "Replay" : "Play";
  draw();
}

function tick(now) {
  if (playing) {
    at = Math.min(duration, at + ((now - last) / 1000) * Number($("speed").value));
    if (at >= duration) playing = false;
  }
  last = now;
  show();
  requestAnimationFrame(tick);
}

function jump(t) {
  at = Math.max(0, Math.min(duration, t));
  show();
}

async function start() {
  const info = await (await fetch("info")).json();
  duration = info.duration;
  document.title = `tma replay: ${info.title}`;
  $("title").textContent = info.title;
  $("seek").max = String(duration);
  for (const event of info.events) {
    const item = document.createElement("li");
    const button = document.createElement("button");
    button.type = "button";
    button.textContent = `${clock(event.t)}  ${event.text}`;
    button.addEventListener("click", () => jump(event.t));
    item.append(button);
    $("events").append(item);
  }
  if (!info.events.length) $("events").textContent = "None.";
  $("play").addEventListener("click", () => {
    if (!playing && at >= duration) at = 0;
    playing = !playing;
  });
  $("seek").addEventListener("input", () => jump(Number($("seek").value)));
  document.addEventListener("keydown", (event) => {
    if (event.target instanceof HTMLSelectElement) return;
    if (event.key === " ") { event.preventDefault(); $("play").click(); }
    if (event.key === "ArrowLeft") jump(at - 5);
    if (event.key === "ArrowRight") jump(at + 5);
  });
  requestAnimationFrame((now) => { last = now; tick(now); });
}

start();
