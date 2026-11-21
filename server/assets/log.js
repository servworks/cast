"use strict";
document.getElementById("live-log").hidden = false;
const output = document.getElementById("log");
const status = document.getElementById("log-status");
const follow = document.getElementById("follow");
const source = new EventSource(output.dataset.stream);
let decoder = new TextDecoder();
const limit = 2 * 1024 * 1024;
const begin = /^\[muros: begin (.+)\]$/;
const end = /^\[muros: (end|failed) (.+) after ([0-9.]+s)\]$/;
let groups = [];
let partial = "";
let size = 0;

function container() {
  return groups.length ? groups[groups.length - 1] : output;
}

// Appends one complete line, opening or closing a step.group section on its markers.
function line(text) {
  const opened = begin.exec(text);
  const closed = end.exec(text);
  if (opened && groups.length < 32) {
    const section = document.createElement("details");
    section.open = true;
    const summary = document.createElement("summary");
    summary.textContent = opened[1];
    section.append(summary);
    container().append(section);
    groups.push(section);
    return;
  }
  if (closed && groups.length && groups[groups.length - 1].firstChild.textContent === closed[2]) {
    const section = groups.pop();
    section.firstChild.textContent += closed[1] === "end" ? ` · ${closed[3]}` : ` · failed after ${closed[3]}`;
    section.classList.toggle("failed", closed[1] === "failed");
    section.open = closed[1] === "failed";
    return;
  }
  container().append(document.createTextNode(text + "\n"));
}

function write(text) {
  const lines = (partial + text).split("\n");
  partial = lines.pop();
  for (const text of lines) line(text);
  size += text.length;
  if (size > limit) {
    while (output.firstChild && output.textContent.length > limit / 2) output.firstChild.remove();
    groups = groups.filter((section) => output.contains(section));
    size = output.textContent.length;
    status.textContent = "Live · browser output trimmed; download the stored log";
  }
  if (follow.checked) output.scrollTop = output.scrollHeight;
}

function reset() {
  decoder = new TextDecoder();
  output.textContent = "";
  groups = [];
  partial = "";
  size = 0;
}

source.addEventListener("reset", (event) => {
  reset();
  status.textContent = JSON.parse(event.data).truncated ? "Live · stored log truncated" : "Live";
});
source.addEventListener("data", (event) => {
  const bytes = Uint8Array.from(atob(event.data), (c) => c.charCodeAt(0));
  write(decoder.decode(bytes, {stream: true}));
});
source.addEventListener("done", () => {
  write(decoder.decode());
  if (partial) line(partial);
  partial = "";
  status.textContent = "Finished · download the stored log for all available output";
  source.close();
});
source.onerror = () => { status.textContent = "Disconnected · reconnecting…"; };
window.addEventListener("pagehide", () => source.close());
