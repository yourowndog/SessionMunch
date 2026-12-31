// Read-only view of the background transport counters. It sends the existing
// {type:"status"} message and renders only numbers and state names.
const FIELDS = ["pending", "connected", "open", "stopped", "acked", "sent", "reconnects"];
function row(list, name, value) {
  const dt = document.createElement("dt");
  dt.textContent = name;
  const dd = document.createElement("dd");
  dd.textContent = String(value);
  dd.dataset.field = name;
  list.append(dt, dd);
}
async function refresh() {
  const list = document.getElementById("status");
  let reply;
  try {
    reply = await chrome.runtime.sendMessage({ type: "status" });
  } catch {
    reply = null;
  }
  list.replaceChildren();
  if (!reply || !reply.stats) {
    row(list, "state", "unavailable");
    return;
  }
  const s = { ...reply.stats, stopped: reply.stopped ?? reply.stats.stopped ?? null };
  for (const f of FIELDS) row(list, f, s[f] ?? null);
  const rejected = Object.values(s.rejected || {}).reduce((a, b) => a + b, 0);
  row(list, "rejected", rejected);
  row(list, "page_shape", reply.page_shape ?? "ok");
  row(list, "checked_at", new Date().toISOString());
}
refresh();
setInterval(refresh, 2000);
