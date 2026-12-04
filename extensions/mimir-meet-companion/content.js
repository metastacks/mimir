(() => {
  const ENDPOINT = "http://127.0.0.1:47831/meet-state";
  let lastSerialized = "";

  function readMeetState() {
    const micBtn = document.querySelector('button[aria-label*="microphone" i]');
    if (!micBtn) {
      return { in_call: false, muted: null, title: document.title, url: location.href };
    }
    const label = (micBtn.getAttribute("aria-label") || "").toLowerCase();
    const muted = label.includes("turn on") ? true : label.includes("turn off") ? false : null;
    return {
      in_call: true,
      muted,
      title: document.title.replace(/\s*-\s*Google Meet$/i, ""),
      url: location.href,
    };
  }

  function pushIfChanged(force = false) {
    const payload = readMeetState();
    const serialized = JSON.stringify(payload);
    if (!force && serialized === lastSerialized) return;
    lastSerialized = serialized;
    fetch(ENDPOINT, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: serialized,
    }).catch(() => {});
  }

  const observer = new MutationObserver(() => pushIfChanged(false));
  observer.observe(document.documentElement, {
    subtree: true,
    attributes: true,
    attributeFilter: ["aria-label", "data-is-muted"],
  });
  window.addEventListener("beforeunload", () => {
    navigator.sendBeacon(ENDPOINT, JSON.stringify({ in_call: false, muted: null }));
  });
  setInterval(() => pushIfChanged(true), 30000);
  pushIfChanged(true);
})();
