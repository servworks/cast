"use strict";
document.getElementById("live-log").hidden = false;
const output = document.getElementById("log");
const status = document.getElementById("log-status");
const follow = document.getElementById("follow");
const source = new EventSource(output.dataset.stream);
let decoder = new TextDecoder();
const limit = 2 * 1024 * 1024;
source.addEventListener("reset", (event) => {
  decoder = new TextDecoder();
  output.textContent = "";
  status.textContent = JSON.parse(event.data).truncated ? "Live · stored log truncated" : "Live";
});
source.addEventListener("data", (event) => {
  const bytes = Uint8Array.from(atob(event.data), (c) => c.charCodeAt(0));
  output.append(document.createTextNode(decoder.decode(bytes, {stream: true})));
  if (output.textContent.length > limit) {
    output.textContent = output.textContent.slice(-limit);
    status.textContent = "Live · browser output trimmed; download the stored log";
  }
  if (follow.checked) output.scrollTop = output.scrollHeight;
});
source.addEventListener("done", () => {
  output.append(document.createTextNode(decoder.decode()));
  status.textContent = "Finished · download the stored log for all available output";
  source.close();
});
source.onerror = () => { status.textContent = "Disconnected · reconnecting…"; };
window.addEventListener("pagehide", () => source.close());
