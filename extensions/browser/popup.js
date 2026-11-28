const api = globalThis.browser ?? globalThis.chrome;

let activeTabId = null;

function sendBg(msg) {
  return new Promise((resolve) => {
    api.runtime.sendMessage(msg, (resp) => resolve(resp || { ok: false }));
  });
}

function setFeedback(text, isError = false) {
  const el = document.getElementById("feedback");
  el.textContent = text;
  el.style.color = isError ? "#f87171" : "#4ade80";
}

function renderStreams(streams) {
  const listEl = document.getElementById("streamList");
  const countEl = document.getElementById("streamCount");
  countEl.textContent = String(streams.length);
  listEl.innerHTML = "";

  if (streams.length === 0) {
    const li = document.createElement("li");
    li.className = "empty";
    li.textContent = "No .m3u8 or .mpd streams detected on this tab.";
    listEl.appendChild(li);
    return;
  }

  for (const s of streams) {
    const li = document.createElement("li");
    li.className = "stream-item";

    const top = document.createElement("div");
    top.className = "stream-top";

    const kind = document.createElement("span");
    kind.className = "stream-kind";
    kind.textContent = s.kind;

    const btn = document.createElement("button");
    btn.textContent = "Download";
    btn.addEventListener("click", async () => {
      const resp = await sendBg({
        action: "sendDownload",
        url: s.url,
        referer: s.referer || "",
        category: "video_media",
      });
      if (resp.ok) {
        setFeedback(`Queued: ${resp.filename || s.kind}`);
      } else {
        setFeedback(resp.error || "Failed to send stream", true);
      }
    });

    top.appendChild(kind);
    top.appendChild(btn);

    const urlDiv = document.createElement("div");
    urlDiv.className = "stream-url";
    urlDiv.textContent = s.url;

    li.appendChild(top);
    li.appendChild(urlDiv);
    listEl.appendChild(li);
  }
}

async function init() {
  const tabs = await api.tabs.query({ active: true, currentWindow: true });
  activeTabId = tabs[0] ? tabs[0].id : null;

  const state = await sendBg({ action: "getState", tabId: activeTabId });
  const toggle = document.getElementById("interceptToggle");
  toggle.checked = Boolean(state.interceptEnabled);

  const dot = document.getElementById("hostDot");
  const statusEl = document.getElementById("hostStatus");
  if (state.host && state.host.ok && state.host.connected) {
    dot.className = "dot ok";
    statusEl.textContent = "Connected to RustyDM";
  } else if (state.host && state.host.ok) {
    dot.className = "dot warn";
    statusEl.textContent = "Host OK (daemon offline)";
  } else {
    dot.className = "dot err";
    statusEl.textContent = "Host not registered";
  }

  renderStreams(state.streams || []);

  toggle.addEventListener("change", async () => {
    await sendBg({ action: "toggleIntercept", enabled: toggle.checked });
  });

  document.getElementById("sendUrlBtn").addEventListener("click", async () => {
    const input = document.getElementById("quickUrl");
    const url = input.value.trim();
    if (!url) return;
    const resp = await sendBg({
      action: "sendDownload",
      url,
      referer: tabs[0] ? tabs[0].url : "",
      category: "general",
    });
    if (resp.ok) {
      input.value = "";
      setFeedback(`Queued: ${resp.filename || "download"}`);
    } else {
      setFeedback(resp.error || "Failed to send URL", true);
    }
  });
}

init();
