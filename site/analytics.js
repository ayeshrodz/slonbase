// Page statistics with Google Analytics 4, shared by the project page, the documentation and the 404 page.
//
// Nothing here runs unless the deploy sets a measurement ID (the repository variable
// GA_MEASUREMENT_ID, see MAINTAINING.md): local builds, forks and the page's own checks send nothing.
// The ID is public by design; it is on every page that uses Google Analytics.
//
// Privacy:
// - Consent Mode v2: storage is denied until the visitor accepts, so before that Google gets only
//   cookieless pings, and a visitor who declines stays that way.
// - "Do Not Track" and "Global Privacy Control" are honoured: no script is loaded for those visitors.
// - No advertising features, no Google signals, no user ids.
// The choice is kept in this browser (localStorage "analytics-consent"); the footer's
// "Analytics settings" link, or the address #analytics-settings, asks again.
(function () {
  var ID = "";
  if (!ID) return;
  var nav = navigator;
  if (nav.doNotTrack === "1" || window.doNotTrack === "1" || nav.globalPrivacyControl === true) return;

  var KEY = "analytics-consent";
  function stored() { try { return localStorage.getItem(KEY); } catch (e) { return null; } }
  function store(v) { try { localStorage.setItem(KEY, v); } catch (e) {} }

  window.dataLayer = window.dataLayer || [];
  function gtag() { window.dataLayer.push(arguments); }
  gtag("consent", "default", { analytics_storage: "denied", ad_storage: "denied", ad_user_data: "denied", ad_personalization: "denied" });
  if (stored() === "granted") gtag("consent", "update", { analytics_storage: "granted" });
  gtag("js", new Date());
  gtag("config", ID, { allow_google_signals: false, allow_ad_personalization_signals: false });
  var s = document.createElement("script");
  s.async = true;
  s.src = "https://www.googletagmanager.com/gtag/js?id=" + encodeURIComponent(ID);
  document.head.appendChild(s);

  // what the page's visitors do, without anything personal: which way to install they look at or copy,
  // and which downloads and project links they follow
  function track(name, params) { gtag("event", name, params); }
  function platformOf(el) {
    var tab = el.closest && el.closest("#install") && document.querySelector("#install .tabs [role=tab][aria-selected=true]");
    return tab ? tab.textContent.trim().toLowerCase().replace(/\s+/g, "-") : "";
  }
  document.addEventListener("click", function (e) {
    var t = e.target.closest ? e.target.closest("button, a") : null;
    if (!t) return;
    if (t.hasAttribute("data-copy-text")) track("install_copy", { platform: "linux-script", place: "hero" });
    else if (t.hasAttribute("data-copy-active")) track("install_copy", { platform: platformOf(t) || "unknown", place: "install" });
    else if (t.getAttribute("role") === "tab" && t.closest("#install")) track("install_tab", { platform: t.textContent.trim().toLowerCase().replace(/\s+/g, "-") });
    else if (t.tagName === "A") {
      var h = t.getAttribute("href") || "";
      if (h.indexOf("/releases/download/") > -1) track("download_click", { file_name: h.split("/").pop() });
      else if (h.indexOf("github.com/ayeshrodz/slonbase") > -1) track("github_click", { link_url: h.replace(/^https?:\/\//, "").slice(0, 100) });
    }
  }, true);

  // the consent banner
  var bar = null;
  function close() { if (bar) { bar.remove(); bar = null; } }
  function choose(v) {
    store(v);
    gtag("consent", "update", { analytics_storage: v === "granted" ? "granted" : "denied" });
    close();
  }
  function ask() {
    if (bar) return;
    if (!document.getElementById("analytics-style")) {
      var st = document.createElement("style");
      st.id = "analytics-style";
      st.textContent =
        "#analytics-bar{position:fixed;z-index:200;left:16px;right:16px;bottom:16px;max-width:560px;margin-inline:auto;padding:16px 18px;border:1px solid var(--line-2,GrayText);border-radius:12px;background:var(--surface,Canvas);color:var(--ink,CanvasText);font:14px/1.5 var(--font,system-ui,sans-serif);box-shadow:0 12px 40px rgb(0 0 0 / .18)}" +
        "#analytics-bar p{margin:0 0 12px}#analytics-bar a{color:inherit;text-decoration:underline}" +
        "#analytics-bar .row{display:flex;gap:8px;flex-wrap:wrap}" +
        "#analytics-bar button{height:44px;padding:0 18px;border-radius:10px;border:1px solid var(--line-2,GrayText);background:var(--control,ButtonFace);color:var(--ink,ButtonText);font:500 14px var(--font,system-ui,sans-serif);cursor:pointer}" +
        "#analytics-bar button.yes{background:var(--primary,Highlight);color:var(--primary-ink,HighlightText);border-color:transparent}" +
        "#analytics-bar button:focus-visible{outline:none;box-shadow:0 0 0 3px var(--accent-ring,Highlight)}";
      document.head.appendChild(st);
    }
    bar = document.createElement("div");
    bar.id = "analytics-bar";
    bar.setAttribute("role", "region");
    bar.setAttribute("aria-label", "Analytics");
    bar.innerHTML = '<p>May we count visits with Google Analytics, using a cookie? It shows which pages and install options people use, nothing personal. <a href="/docs/privacy/">What is collected</a></p>' +
      '<div class="row"><button type="button" class="yes">Accept</button><button type="button" class="no">Decline</button></div>';
    bar.querySelector(".yes").addEventListener("click", function () { choose("granted"); });
    bar.querySelector(".no").addEventListener("click", function () { choose("denied"); });
    document.body.appendChild(bar);
  }
  function settings() { return location.hash === "#analytics-settings"; }
  function ready() {
    document.querySelectorAll("[data-analytics-settings]").forEach(function (a) { a.hidden = false; });
    if (stored() === null || settings()) ask();
  }
  addEventListener("hashchange", function () { if (settings()) ask(); });
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", ready); else ready();
})();
