'use strict';

/*
 * Flit Browser Helper - background service worker (Manifest V3).
 *
 * Talks to the Flit native messaging host "com.flit.host" using one short-lived
 * native port per request. Every request has a timeout so a missing or wedged
 * host can never block the browser's own download flow for long.
 */

const NATIVE_HOST_NAME = 'com.flit.host';
const HOST_TIMEOUT_MS = 3000;
const CAPTURE_TIMEOUT_MS = 2500;
const PING_TIMEOUT_MS = 2500;
const BADGE_CLEAR_MS = 3500;
const MAX_COLLECTED_LINKS = 5000;
const MAX_LINK_TEXT_LENGTH = 300;

const BADGE_COLORS = Object.freeze({
  success: '#15803d',
  error: '#b42318'
});

const MENU_IDS = Object.freeze({
  downloadLink: 'flit-download-link',
  downloadMedia: 'flit-download-media',
  collectLinks: 'flit-collect-links'
});

// Download ids currently being evaluated or cancelled by this worker. This
// keeps duplicate onCreated notifications from starting two handoffs.
const handledDownloadIds = new Set();

// ---------------------------------------------------------------------------
// Small shared helpers
// ---------------------------------------------------------------------------

function formatErrorMessage(error) {
  if (!error) return 'Unknown error';
  if (typeof error === 'string') return error;
  if (typeof error.message === 'string' && error.message) return error.message;
  try {
    return String(error);
  } catch (_) {
    return 'Unknown error';
  }
}

function isHttpUrl(value) {
  return typeof value === 'string' && /^https?:\/\//i.test(value.trim());
}

function notRunningResponse() {
  return { ok: false, accepted: false, reason: 'not_running' };
}

function failedCollectResult(reason) {
  return { ok: false, accepted: false, reason: reason || 'not_running', linkCount: 0 };
}

function isAccepted(response) {
  return Boolean(response && response.ok === true && response.accepted === true);
}

function getUserAgent() {
  try {
    return typeof navigator !== 'undefined' && typeof navigator.userAgent === 'string'
      ? navigator.userAgent
      : null;
  } catch (_) {
    return null;
  }
}

/**
 * Builds a Cookie header value for a single URL. HttpOnly cookies are included
 * because the browser's cookie store returns them here and download servers
 * commonly need session cookies. Expired cookies are already omitted by Chrome.
 */
async function getCookieHeader(url) {
  if (!isHttpUrl(url)) return null;

  try {
    const cookies = await chrome.cookies.getAll({ url });
    if (!Array.isArray(cookies) || cookies.length === 0) return null;

    const parts = [];
    for (const cookie of cookies) {
      if (cookie && typeof cookie.name === 'string' && typeof cookie.value === 'string') {
        parts.push(`${cookie.name}=${cookie.value}`);
      }
    }
    return parts.length > 0 ? parts.join('; ') : null;
  } catch (error) {
    console.warn('Flit: could not read cookies:', formatErrorMessage(error));
    return null;
  }
}

async function isAutoCaptureEnabled() {
  try {
    const stored = await chrome.storage.local.get({ autoCapture: true });
    return stored.autoCapture !== false;
  } catch (error) {
    console.warn('Flit: could not read settings:', formatErrorMessage(error));
    // Fail closed: if settings cannot be read, do not silently capture downloads.
    return false;
  }
}

// ---------------------------------------------------------------------------
// Native messaging
// ---------------------------------------------------------------------------

/**
 * Converts a host reply into one of two stable shapes:
 *   accepted: { ok: true, accepted: true, running: <bool>, reason: null }
 *   refused : { ok: false, accepted: false, reason: <string> }
 * Anything malformed is treated as "not_running" (as is no reply / disconnect).
 */
function normalizeHostResponse(response) {
  if (!response || typeof response !== 'object' || Array.isArray(response)) {
    return notRunningResponse();
  }

  if (response.ok === true && response.accepted === true) {
    return {
      ok: true,
      accepted: true,
      running: response.running === true,
      reason: null
    };
  }

  if (response.ok === false && response.accepted === false) {
    const reason = typeof response.reason === 'string' && response.reason.trim() !== ''
      ? response.reason
      : 'not_running';
    return { ok: false, accepted: false, reason };
  }

  return notRunningResponse();
}

/**
 * Sends one plain JSON object to the Flit native host and resolves with the
 * normalized reply. The native port is always disconnected and its listeners
 * removed before the promise settles.
 */
function sendToHost(message, timeoutMs = HOST_TIMEOUT_MS) {
  return new Promise((resolve) => {
    let port = null;
    let settled = false;
    let timerId = null;

    const finish = (response) => {
      if (settled) return;
      settled = true;

      if (timerId !== null) {
        clearTimeout(timerId);
        timerId = null;
      }

      if (port) {
        try {
          port.onMessage.removeListener(onMessage);
        } catch (_) {
          // Port may already be gone; nothing else to clean up.
        }
        try {
          port.onDisconnect.removeListener(onDisconnect);
        } catch (_) {
          // Port may already be gone; nothing else to clean up.
        }
        try {
          port.disconnect();
        } catch (_) {
          // Port may already be disconnected.
        }
      }

      resolve(normalizeHostResponse(response));
    };

    function onMessage(response) {
      finish(response);
    }

    function onDisconnect() {
      // Reading lastError prevents "Unchecked runtime.lastError" console noise
      // when the host manifest is missing or the host exits before replying.
      void chrome.runtime.lastError;
      finish(null);
    }

    try {
      port = chrome.runtime.connectNative(NATIVE_HOST_NAME);
    } catch (error) {
      void chrome.runtime.lastError;
      console.warn('Flit: could not connect to native host:', formatErrorMessage(error));
      resolve(notRunningResponse());
      return;
    }

    // Attach listeners before sending so a very fast reply cannot be missed.
    port.onMessage.addListener(onMessage);
    port.onDisconnect.addListener(onDisconnect);

    timerId = setTimeout(() => {
      finish(null);
    }, timeoutMs);

    try {
      port.postMessage(message);
    } catch (error) {
      console.warn('Flit: could not send message to native host:', formatErrorMessage(error));
      finish(null);
    }
  });
}

function pingHost() {
  return sendToHost({ type: 'ping' }, PING_TIMEOUT_MS).then((response) => {
    const running = isAccepted(response) && response.running === true;
    if (running) {
      return { ok: true, accepted: true, running: true, reason: null };
    }
    return {
      ok: false,
      accepted: false,
      running: false,
      reason: response && typeof response.reason === 'string' && response.reason
        ? response.reason
        : 'not_running'
    };
  });
}

// ---------------------------------------------------------------------------
// Badge feedback (used only for explicit manual actions)
// ---------------------------------------------------------------------------

let badgeClearTimer = null;
let badgeGeneration = 0;

function clearBadge() {
  try {
    chrome.action.setBadgeText({ text: '' }, () => {
      void chrome.runtime.lastError;
    });
  } catch (_) {
    // The action badge is unavailable; there is nothing useful to do.
  }
}

/**
 * Shows a short-lived check mark or exclamation mark on the toolbar icon.
 * Auto-capture stays silent so bulk downloads do not flicker the badge.
 */
async function flashBadge(text, backgroundColor) {
  const generation = ++badgeGeneration;
  if (badgeClearTimer !== null) {
    clearTimeout(badgeClearTimer);
    badgeClearTimer = null;
  }

  try {
    await chrome.action.setBadgeBackgroundColor({ color: backgroundColor });
    await chrome.action.setBadgeText({ text });
  } catch (error) {
    return;
  }

  // A newer badge replaced this one while the API calls were in flight.
  if (generation !== badgeGeneration) return;

  badgeClearTimer = setTimeout(() => {
    badgeClearTimer = null;
    if (generation !== badgeGeneration) return;
    clearBadge();
  }, BADGE_CLEAR_MS);
}

// ---------------------------------------------------------------------------
// Automatic download capture
// ---------------------------------------------------------------------------

function basenameFromPath(filePath) {
  if (typeof filePath !== 'string' || filePath === '') return null;
  const parts = filePath.split(/[\\/]/);
  for (let i = parts.length - 1; i >= 0; i -= 1) {
    const part = parts[i].trim();
    if (part) return part;
  }
  return null;
}

function newRequestId() {
  try {
    if (globalThis.crypto && typeof globalThis.crypto.randomUUID === 'function') {
      return globalThis.crypto.randomUUID();
    }
  } catch (_) {
    // Fall through to the time/random fallback.
  }
  return `${Date.now()}-${Math.random().toString(36).slice(2)}`;
}

/**
 * chrome.downloads.onCreated handler.
 *
 * The browser download is cancelled only after Flit explicitly accepts the
 * handoff. If Flit is stopped, rejects it, or does not reply in time, the
 * browser keeps its download untouched.
 */
async function handleDownloadCreated(item) {
  if (!item || typeof item.id !== 'number') return;

  const id = item.id;
  if (handledDownloadIds.has(id)) return;

  // Never capture downloads created by this extension itself (none today, but
  // this guards against accidental loops if that changes later).
  if (item.byExtensionId && item.byExtensionId === chrome.runtime.id) return;

  handledDownloadIds.add(id);
  try {
    if (!isHttpUrl(item.url)) return;
    if (item.finalUrl && !isHttpUrl(item.finalUrl)) return;

    const url = isHttpUrl(item.finalUrl) ? item.finalUrl : item.url;
    if (!(await isAutoCaptureEnabled())) return;

    const cookies = await getCookieHeader(url);
    const totalBytes = Number.isFinite(item.totalBytes) && item.totalBytes > 0
      ? item.totalBytes
      : null;

    const requestId = newRequestId();
    const captureMessage = {
      type: 'capture_download',
      request_id: requestId,
      url,
      filename: basenameFromPath(item.filename),
      referrer: item.referrer || null,
      cookies,
      user_agent: getUserAgent(),
      mime: item.mime || null,
      total_bytes: totalBytes
    };
    let response = await sendToHost(captureMessage, CAPTURE_TIMEOUT_MS);
    // Retrying the same request id is idempotent in Flit; it reconciles the case where
    // Flit accepted the first request after the reply timed out.
    if (!isAccepted(response) && response && response.reason === 'app_timeout') {
      response = await sendToHost(captureMessage, CAPTURE_TIMEOUT_MS);
    }

    if (!isAccepted(response)) return;

    // Cancel the browser download and remove its history entry. We never call
    // removeFile(), so a partially downloaded file on disk is not deleted here.
    try {
      await chrome.downloads.cancel(id);
    } catch (error) {
      // It may have completed a moment before the cancel arrived; still try to
      // tidy the downloads list below.
      console.warn('Flit: could not cancel browser download:', formatErrorMessage(error));
    }
    try {
      await chrome.downloads.erase({ id });
    } catch (error) {
      console.warn('Flit: could not erase browser download entry:', formatErrorMessage(error));
    }
  } catch (error) {
    console.warn('Flit: auto-capture failed:', formatErrorMessage(error));
  } finally {
    handledDownloadIds.delete(id);
  }
}

// ---------------------------------------------------------------------------
// Manual link / media handoff
// ---------------------------------------------------------------------------

async function handleManualHandoff(targetUrl, referrer) {
  // Only real web URLs can be handed to Flit. Non-HTTP(S) targets are ignored.
  if (!isHttpUrl(targetUrl)) return;

  try {
    const cookies = await getCookieHeader(targetUrl);
    const captureMessage = {
      type: 'capture_download',
      request_id: newRequestId(),
      url: targetUrl,
      filename: null,
      referrer: referrer || null,
      cookies,
      user_agent: getUserAgent(),
      mime: null,
      total_bytes: null
    };
    let response = await sendToHost(captureMessage, CAPTURE_TIMEOUT_MS);
    if (!isAccepted(response) && response && response.reason === 'app_timeout') {
      response = await sendToHost(captureMessage, CAPTURE_TIMEOUT_MS);
    }

    if (isAccepted(response)) {
      void flashBadge('\u2713', BADGE_COLORS.success);
      return;
    }

    // Flit did not take it. Open the target in a new tab so the user's
    // right-click action still leads somewhere (the browser then handles it).
    void flashBadge('!', BADGE_COLORS.error);
    try {
      await chrome.tabs.create({ url: targetUrl, active: true });
    } catch (error) {
      console.warn('Flit: could not open fallback tab:', formatErrorMessage(error));
    }
  } catch (error) {
    console.warn('Flit: manual handoff failed:', formatErrorMessage(error));
    void flashBadge('!', BADGE_COLORS.error);
  }
}

// ---------------------------------------------------------------------------
// Collect links from the current page
// ---------------------------------------------------------------------------

/**
 * This function is serialized and injected into the page by
 * chrome.scripting.executeScript, so it must stay completely self-contained
 * (no references to background.js helpers or outer constants).
 */
function collectLinksInPage() {
  const MAX_LINKS = 5000;
  const MAX_TEXT_LENGTH = 300;
  const seen = new Set();
  const links = [];
  const anchors = document.querySelectorAll('a[href]');

  for (const anchor of anchors) {
    if (links.length >= MAX_LINKS) break;

    let url = '';
    try {
      // HTMLAnchorElement.href resolves relative links to absolute URLs.
      url = anchor.href;
    } catch (_) {
      continue;
    }

    if (typeof url !== 'string' || !/^https?:\/\//i.test(url)) continue;
    if (seen.has(url)) continue;
    seen.add(url);

    const rawText = anchor.innerText || anchor.title || '';
    const text = (typeof rawText === 'string' ? rawText : '').trim().slice(0, MAX_TEXT_LENGTH);
    links.push({ url, text });
  }

  return {
    pageUrl: location.href,
    pageTitle: document.title || '',
    links
  };
}

async function collectAndSendLinksFromTab(tab, pageUrlFallback) {
  try {
    if (!tab || typeof tab.id !== 'number') {
      void flashBadge('!', BADGE_COLORS.error);
      return failedCollectResult('no_active_tab');
    }

    const tabUrl = isHttpUrl(tab.url) ? tab.url : null;
    const fallbackUrl = isHttpUrl(pageUrlFallback) ? pageUrlFallback : null;
    if (!tabUrl && !fallbackUrl) {
      void flashBadge('!', BADGE_COLORS.error);
      return failedCollectResult('unsupported_page');
    }

    let injectionResults;
    try {
      injectionResults = await chrome.scripting.executeScript({
        target: { tabId: tab.id },
        func: collectLinksInPage
      });
    } catch (error) {
      // Restricted pages (chrome://, the Web Store, PDF viewer, etc.) reject
      // script injection; report that separately from an unreachable host.
      console.warn('Flit: cannot read links from this page:', formatErrorMessage(error));
      void flashBadge('!', BADGE_COLORS.error);
      return failedCollectResult('cannot_access_page');
    }

    const collected = injectionResults && injectionResults[0]
      ? injectionResults[0].result
      : null;
    if (!collected || !Array.isArray(collected.links)) {
      void flashBadge('!', BADGE_COLORS.error);
      return failedCollectResult('cannot_access_page');
    }

    const pageUrl = (isHttpUrl(collected.pageUrl) ? collected.pageUrl : null) || tabUrl || fallbackUrl;
    if (!pageUrl) {
      void flashBadge('!', BADGE_COLORS.error);
      return failedCollectResult('unsupported_page');
    }

    const pageTitle = typeof collected.pageTitle === 'string' && collected.pageTitle !== ''
      ? collected.pageTitle
      : (typeof tab.title === 'string' ? tab.title : '');

    // Re-validate the injected result before it crosses the native boundary.
    const links = [];
    const seen = new Set();
    for (const rawLink of collected.links) {
      if (links.length >= MAX_COLLECTED_LINKS) break;
      if (!rawLink || typeof rawLink.url !== 'string' || !isHttpUrl(rawLink.url)) continue;
      if (seen.has(rawLink.url)) continue;
      seen.add(rawLink.url);
      const text = typeof rawLink.text === 'string'
        ? rawLink.text.slice(0, MAX_LINK_TEXT_LENGTH)
        : '';
      links.push({ url: rawLink.url, text });
    }

    const cookies = await getCookieHeader(pageUrl);
    const response = await sendToHost(
      {
        type: 'collect_links',
        page_url: pageUrl,
        page_title: pageTitle,
        referrer: tabUrl || pageUrl,
        cookies,
        links
      },
      HOST_TIMEOUT_MS
    );

    if (isAccepted(response)) {
      void flashBadge('\u2713', BADGE_COLORS.success);
      return { ok: true, accepted: true, reason: null, linkCount: links.length };
    }

    void flashBadge('!', BADGE_COLORS.error);
    return {
      ok: false,
      accepted: false,
      reason: response.reason || 'not_running',
      linkCount: links.length
    };
  } catch (error) {
    console.warn('Flit: collecting page links failed:', formatErrorMessage(error));
    void flashBadge('!', BADGE_COLORS.error);
    return failedCollectResult('unexpected_error');
  }
}

async function collectLinksFromActiveTab() {
  let tabs;
  try {
    tabs = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
  } catch (error) {
    console.warn('Flit: could not find the active tab:', formatErrorMessage(error));
    void flashBadge('!', BADGE_COLORS.error);
    return failedCollectResult('no_active_tab');
  }

  const tab = Array.isArray(tabs) ? tabs[0] : null;
  if (!tab || typeof tab.id !== 'number') {
    void flashBadge('!', BADGE_COLORS.error);
    return failedCollectResult('no_active_tab');
  }

  return collectAndSendLinksFromTab(tab, tab.url || null);
}

// ---------------------------------------------------------------------------
// Context menus
// ---------------------------------------------------------------------------

function createContextMenus() {
  const create = (properties) => {
    chrome.contextMenus.create(properties, () => {
      // Read lastError so a duplicate-id race does not log unchecked errors.
      void chrome.runtime.lastError;
    });
  };

  create({
    id: MENU_IDS.downloadLink,
    title: 'Download with Flit',
    contexts: ['link']
  });
  create({
    id: MENU_IDS.downloadMedia,
    title: 'Download with Flit',
    contexts: ['video', 'audio', 'image']
  });
  create({
    id: MENU_IDS.collectLinks,
    title: 'Send page links to Flit',
    contexts: ['page'],
    // Script injection is only attempted on regular web pages.
    documentUrlPatterns: ['http://*/*', 'https://*/*']
  });
}

function setupContextMenus() {
  // Menus survive service-worker restarts, so rebuild from a clean slate on
  // install/update/startup to make the setup idempotent.
  chrome.contextMenus.removeAll(() => {
    void chrome.runtime.lastError;
    createContextMenus();
  });
}

function handleContextMenuClick(info, tab) {
  if (!info) return;

  const pageReferrer = info.pageUrl || (tab && tab.url) || null;

  switch (info.menuItemId) {
    case MENU_IDS.downloadLink:
      void handleManualHandoff(info.linkUrl, pageReferrer);
      break;
    case MENU_IDS.downloadMedia:
      void handleManualHandoff(info.srcUrl, pageReferrer);
      break;
    case MENU_IDS.collectLinks:
      if (tab && typeof tab.id === 'number') {
        void collectAndSendLinksFromTab(tab, info.pageUrl || null);
      } else {
        void flashBadge('!', BADGE_COLORS.error);
      }
      break;
    default:
      break;
  }
}

// ---------------------------------------------------------------------------
// Messages from the popup
// ---------------------------------------------------------------------------

function respondSafely(sendResponse, payload) {
  try {
    sendResponse(payload);
  } catch (_) {
    // The popup was closed before the reply arrived; nothing to do.
  }
}

function handleRuntimeMessage(message, sender, sendResponse) {
  if (!message || typeof message !== 'object') return false;

  if (message.type === 'flit:ping') {
    pingHost().then(
      (result) => respondSafely(sendResponse, result),
      () => respondSafely(sendResponse, {
        ok: false,
        accepted: false,
        running: false,
        reason: 'not_running'
      })
    );
    return true;
  }

  if (message.type === 'flit:collect-active-tab') {
    collectLinksFromActiveTab().then(
      (result) => respondSafely(sendResponse, result),
      () => respondSafely(sendResponse, failedCollectResult('unexpected_error'))
    );
    return true;
  }

  return false;
}

// ---------------------------------------------------------------------------
// Event registration (must happen synchronously at the top level for MV3)
// ---------------------------------------------------------------------------

chrome.runtime.onInstalled.addListener(() => {
  setupContextMenus();
  clearBadge();
});

chrome.runtime.onStartup.addListener(() => {
  setupContextMenus();
  clearBadge();
});

chrome.downloads.onCreated.addListener((item) => {
  void handleDownloadCreated(item);
});

chrome.contextMenus.onClicked.addListener(handleContextMenuClick);

chrome.runtime.onMessage.addListener(handleRuntimeMessage);
