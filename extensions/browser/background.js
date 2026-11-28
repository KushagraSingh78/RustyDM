const api = globalThis.browser ?? globalThis.chrome;
const NATIVE_HOST_NAME = "com.rustydm.native";
const MAX_STREAMS_PER_TAB = 30;

// tabId -> Array<{ url, kind, referer, detectedAt }>
const tabStreams = new Map();

async function isInterceptionEnabled() {
  const res = await api.storage.local.get({ interceptEnabled: true });
  return Boolean(res.interceptEnabled);
}

async function getCookieHeader(url) {
  try {
    const cookies = await api.cookies.getAll({ url });
    if (!cookies || cookies.length === 0) return "";
    return cookies.map((c) => `${c.name}=${c.value}`).join("; ");
  } catch {
    return "";
  }
}

function sendToNativeHost(payload) {
  return new Promise((resolve) => {
    try {
      api.runtime.sendNativeMessage(NATIVE_HOST_NAME, payload, (response) => {
        const lastErr = api.runtime.lastError;
        if (lastErr) {
          resolve({ ok: false, error: lastErr.message });
          return;
        }
        resolve(response ?? { ok: false, error: "Empty native host response" });
      });
    } catch (err) {
      resolve({ ok: false, error: String(err) });
    }
  });
}

function basenameFromFilename(fullPath) {
  if (!fullPath) return undefined;
  const parts = fullPath.split(/[\\/]/);
  const last = parts[parts.length - 1];
  return last && last.trim().length > 0 ? last.trim() : undefined;
}

api.downloads.onCreated.addListener(async (item) => {
  if (!item || !item.url) return;
  if (item.byExtensionId && item.byExtensionId === api.runtime.id) {
    return;
  }
  const targetUrl = item.finalUrl || item.url;
  if (!targetUrl.startsWith("http://") && !targetUrl.startsWith("https://")) {
    return;
  }

  const enabled = await isInterceptionEnabled();
  if (!enabled) return;

  // Pause the browser download first so it can safely resume if RustyDM is unavailable.
  try {
    await api.downloads.pause(item.id);
  } catch {
    // Ignore if already completed or pause not supported for this item.
  }

  const cookies = await getCookieHeader(targetUrl);
  const resp = await sendToNativeHost({
    type: "download",
    url: targetUrl,
    filename: basenameFromFilename(item.filename),
    referer: item.referrer || "",
    cookies,
    user_agent: navigator.userAgent || "",
    category: "general",
  });

  if (resp.ok) {
    try {
      await api.downloads.cancel(item.id);
      await api.downloads.erase({ id: item.id });
    } catch {
      // Ignore if already removed.
    }
  } else {
    console.warn("[RustyDM] Native handoff failed, resuming in browser:", resp.error);
    try {
      await api.downloads.resume(item.id);
    } catch {
      // Ignore if item already finished before pause took effect.
    }
  }
});

function detectStreamKind(url, contentType) {
  const lowerUrl = (url || "").toLowerCase().split("?")[0];
  const lowerCt = (contentType || "").toLowerCase();

  if (
    lowerUrl.endsWith(".m3u8") ||
    lowerCt.includes("application/vnd.apple.mpegurl") ||
    lowerCt.includes("application/x-mpegurl")
  ) {
    return "HLS (.m3u8)";
  }

  if (lowerUrl.endsWith(".mpd") || lowerCt.includes("application/dash+xml")) {
    return "DASH (.mpd)";
  }

  return null;
}

async function recordSniffedStream(tabId, streamUrl, kind) {
  if (typeof tabId !== "number" || tabId < 0) return;
  let referer = "";
  try {
    const tab = await api.tabs.get(tabId);
    if (tab && tab.url) referer = tab.url;
  } catch {
    // Tab may no longer exist.
  }

  const list = tabStreams.get(tabId) || [];
  if (list.some((entry) => entry.url === streamUrl)) {
    return;
  }
  list.unshift({
    url: streamUrl,
    kind,
    referer,
    detectedAt: Date.now(),
  });
  if (list.length > MAX_STREAMS_PER_TAB) {
    list.length = MAX_STREAMS_PER_TAB;
  }
  tabStreams.set(tabId, list);

  try {
    await api.action.setBadgeText({
      tabId,
      text: String(list.length),
    });
    await api.action.setBadgeBackgroundColor({
      tabId,
      color: "#3b82f6",
    });
  } catch {
    // Ignore badge update errors on restricted tabs.
  }
}

api.webRequest.onBeforeRequest.addListener(
  (details) => {
    const kind = detectStreamKind(details.url, "");
    if (kind) {
      recordSniffedStream(details.tabId, details.url, kind);
    }
  },
  { urls: ["<all_urls>"] }
);

api.webRequest.onHeadersReceived.addListener(
  (details) => {
    const headers = details.responseHeaders || [];
    const ctHeader = headers.find(
      (h) => h.name && h.name.toLowerCase() === "content-type"
    );
    const kind = detectStreamKind(details.url, ctHeader ? ctHeader.value : "");
    if (kind) {
      recordSniffedStream(details.tabId, details.url, kind);
    }
  },
  { urls: ["<all_urls>"] },
  ["responseHeaders"]
);

api.tabs.onRemoved.addListener((tabId) => {
  tabStreams.delete(tabId);
});

api.tabs.onUpdated.addListener((tabId, changeInfo) => {
  if (changeInfo.status === "loading" && changeInfo.url) {
    tabStreams.delete(tabId);
    api.action.setBadgeText({ tabId, text: "" }).catch(() => {});
  }
});

api.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  (async () => {
    if (!msg || !msg.action) {
      sendResponse({ ok: false, error: "Unknown action" });
      return;
    }

    if (msg.action === "getState") {
      const enabled = await isInterceptionEnabled();
      const ping = await sendToNativeHost({ type: "ping" });
      const streams = typeof msg.tabId === "number" ? tabStreams.get(msg.tabId) || [] : [];
      sendResponse({
        ok: true,
        interceptEnabled: enabled,
        host: ping,
        streams,
      });
      return;
    }

    if (msg.action === "toggleIntercept") {
      await api.storage.local.set({ interceptEnabled: Boolean(msg.enabled) });
      sendResponse({ ok: true, interceptEnabled: Boolean(msg.enabled) });
      return;
    }

    if (msg.action === "sendDownload") {
      const url = (msg.url || "").trim();
      if (!url) {
        sendResponse({ ok: false, error: "URL is required" });
        return;
      }
      const cookies = await getCookieHeader(url);
      const resp = await sendToNativeHost({
        type: "download",
        url,
        referer: msg.referer || "",
        cookies,
        user_agent: navigator.userAgent || "",
        category: msg.category || "general",
      });
      sendResponse(resp);
    }
  })();

  return true;
});
