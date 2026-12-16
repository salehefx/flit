'use strict';

/*
 * Popup controller for Flit Browser Helper.
 * The popup only talks to background.js (service worker), which owns the
 * native messaging connection and the page link collector.
 */

const PING_MESSAGE = { type: 'flit:ping' };
const COLLECT_MESSAGE = { type: 'flit:collect-active-tab' };

const BUTTON_LABEL_IDLE = 'Send links on this page to Flit';
const BUTTON_LABEL_BUSY = 'Sending links\u2026';

const DEFAULT_AUTO_CAPTURE_HINT = 'Hand new HTTP(S) downloads to Flit automatically.';

const hostStatus = document.getElementById('host-status');
const hostStatusText = document.getElementById('host-status-text');
const autoCaptureToggle = document.getElementById('auto-capture');
const autoCaptureHint = document.getElementById('auto-capture-hint');
const collectButton = document.getElementById('collect-links');
const collectButtonLabel = document.getElementById('collect-button-label');
const collectStatus = document.getElementById('collect-status');

function setHostStatus(state) {
  hostStatus.classList.remove('is-checking', 'is-online', 'is-offline');
  hostStatus.classList.add(`is-${state}`);

  if (state === 'online') {
    hostStatusText.textContent = 'Flit is running';
  } else if (state === 'offline') {
    hostStatusText.textContent = 'Flit is not reachable';
  } else {
    hostStatusText.textContent = 'Checking for Flit\u2026';
  }
}

function setCollectStatus(text, tone) {
  collectStatus.classList.remove('is-success', 'is-error', 'is-neutral');
  collectStatus.textContent = text || '';
  if (text) {
    collectStatus.classList.add(`is-${tone || 'neutral'}`);
  }
}

function renderAutoCapture(enabled) {
  autoCaptureToggle.checked = enabled;
  autoCaptureToggle.setAttribute('aria-checked', String(enabled));
}

function setAutoCaptureHint(text) {
  autoCaptureHint.textContent = text || DEFAULT_AUTO_CAPTURE_HINT;
}

async function loadSettings() {
  try {
    const stored = await chrome.storage.local.get({ autoCapture: true });
    renderAutoCapture(stored.autoCapture !== false);
  } catch (_) {
    // Background.js uses the same default, so showing "on" is accurate.
    renderAutoCapture(true);
  }
}

async function saveAutoCapture(enabled) {
  autoCaptureToggle.disabled = true;
  try {
    await chrome.storage.local.set({ autoCapture: enabled });
    setAutoCaptureHint(
      enabled
        ? 'Auto-capture is on. New HTTP(S) downloads go to Flit.'
        : 'Auto-capture is off. The browser keeps new downloads.'
    );
  } catch (_) {
    // Revert the switch so the popup never shows a setting that was not saved.
    renderAutoCapture(!enabled);
    setAutoCaptureHint('Could not save that setting. Try again.');
  } finally {
    autoCaptureToggle.disabled = false;
  }
}

function handleAutoCaptureChange() {
  const enabled = autoCaptureToggle.checked;
  // Keep the ARIA state in sync immediately; the native checkbox itself is
  // what keyboard users toggle.
  autoCaptureToggle.setAttribute('aria-checked', String(enabled));
  void saveAutoCapture(enabled);
}

async function refreshHostStatus() {
  setHostStatus('checking');

  let running = false;
  try {
    const response = await chrome.runtime.sendMessage(PING_MESSAGE);
    running = Boolean(
      response &&
      response.ok === true &&
      response.accepted === true &&
      response.running === true
    );
  } catch (_) {
    running = false;
  }

  setHostStatus(running ? 'online' : 'offline');
  return running;
}

function describeCollectFailure(reason) {
  switch (reason) {
    case 'not_running':
      return 'Flit is not reachable. Start Flit, then try again.';
    case 'app_rejected':
      return 'Flit declined the link handoff. Check Flit and try again.';
    case 'unsupported_page':
    case 'cannot_access_page':
    case 'no_active_tab':
      return "This page can't be read. Open a regular http(s) page and try again.";
    default:
      return 'Could not send links to Flit. Make sure Flit is running and try again.';
  }
}

async function collectLinks() {
  if (collectButton.disabled) return;

  collectButton.disabled = true;
  collectButton.setAttribute('aria-busy', 'true');
  collectButtonLabel.textContent = BUTTON_LABEL_BUSY;
  setCollectStatus('Collecting links from this page\u2026', 'neutral');

  try {
    const response = await chrome.runtime.sendMessage(COLLECT_MESSAGE);

    if (response && response.ok === true && response.accepted === true) {
      setHostStatus('online');
      const count = Number.isFinite(response.linkCount) ? response.linkCount : 0;
      if (count === 0) {
        setCollectStatus('No HTTP(S) links were found on this page.', 'neutral');
      } else {
        setCollectStatus(
          `Sent ${count.toLocaleString()} ${count === 1 ? 'link' : 'links'} to Flit.`,
          'success'
        );
      }
    } else {
      const reason = response && typeof response.reason === 'string' && response.reason
        ? response.reason
        : 'not_running';

      // A protocol-level rejection still proves the host answered.
      if (reason === 'not_running') {
        setHostStatus('offline');
      } else if (reason !== 'cannot_access_page' && reason !== 'unsupported_page' && reason !== 'no_active_tab') {
        setHostStatus('online');
      }

      setCollectStatus(describeCollectFailure(reason), 'error');
    }
  } catch (_) {
    setHostStatus('offline');
    setCollectStatus('Could not reach Flit. Make sure it is running and try again.', 'error');
  } finally {
    collectButton.disabled = false;
    collectButton.removeAttribute('aria-busy');
    collectButtonLabel.textContent = BUTTON_LABEL_IDLE;
  }
}

function init() {
  renderAutoCapture(true);
  setAutoCaptureHint(DEFAULT_AUTO_CAPTURE_HINT);

  autoCaptureToggle.addEventListener('change', handleAutoCaptureChange);
  collectButton.addEventListener('click', () => {
    void collectLinks();
  });

  void loadSettings();
  void refreshHostStatus();
}

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', init, { once: true });
} else {
  init();
}
