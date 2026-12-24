// sections that were on the API page before it was split: their old links still arrive
const moved = {
  "collections": "fields/",
  "upsert": "records/#create-or-update-upsert",
  "batch-requests": "records/#batch-several-writes-at-once",
  "aggregates": "records/#group-and-total-records",
  "record-history": "records/#record-history",
  "sign-in": "auth/",
  "files": "files/",
  "thumbnails": "files/#thumbnails",
  "exact-behaviour": "filtering/",
  "filters-and-api-rules": "filtering/",
  "how-delivery-works": "realtime/#how-delivery-works",
  "realtime": "realtime/#how-delivery-works",
  "custom-realtime-topics": "realtime/#custom-realtime-topics",
  "generated-fields": "fields/#generated-fields",
  "exact-numbers": "fields/#exact-numbers",
  "case-insensitive-text": "fields/#case-insensitive-text",
  "constraints": "fields/#constraints",
  "indexes": "fields/#indexes",
  "full-text-search": "fields/#full-text-search",
  "places": "data/#places",
  "vector-fields": "data/#vector-fields",
  "time-series": "data/#time-series",
  "with-timescaledb": "data/#with-timescaledb",
  "materialized-views": "data/#materialized-views",
  "bulk-import": "data/#bulk-import",
  "roles": "operations/#roles",
  "settings": "operations/#settings"
};
if (/\/docs\/api\/?(index\.html)?$/.test(location.pathname) && Object.hasOwn(moved, location.hash.slice(1))) {
  location.replace(new URL(moved[location.hash.slice(1)], new URL(location.pathname.replace(/(index\.html)?$/, "").replace(/\/?$/, "/"), location.origin)));
}

// The documentation site: theme, copy buttons, the menu on small screens, the outline that
// follows the reading position, and search over every section (search.json).
(function () {
  "use strict";
  var root = document.documentElement;
  var prefix = document.body.dataset.prefix || "";

  // code and tables that scroll sideways can be reached from the keyboard
  document.querySelectorAll(".code pre, .table").forEach(function (el) { el.setAttribute("tabindex", "0"); });

  // theme (shared with the project page); the browser's bar follows it
  var themeBtn = document.getElementById("theme");
  function themeChanged() {
    var dark = root.dataset.theme === "dark";
    themeBtn.setAttribute("aria-pressed", dark ? "true" : "false");
    document.querySelectorAll('meta[name="theme-color"]').forEach(function (m) {
      m.setAttribute("content", getComputedStyle(root).getPropertyValue("--canvas").trim());
      m.removeAttribute("media");
    });
  }
  themeBtn.addEventListener("click", function () {
    var next = root.dataset.theme === "dark" ? "light" : "dark";
    root.dataset.theme = next;
    try {
      localStorage.setItem("theme", next);
    } catch (e) {}
    themeChanged();
  });
  themeChanged();

  // code blocks shown as tabs; the choice is kept, and followed by every group that has it.
  // (without scripts, the blocks are shown one after another)
  var groups = Array.prototype.slice.call(document.querySelectorAll(".tabs")).map(function (box, n) {
    var blocks = Array.prototype.slice.call(box.querySelectorAll(":scope > .code"));
    var bar = document.createElement("div");
    bar.className = "tabbar";
    bar.setAttribute("role", "tablist");
    var buttons = blocks.map(function (block, i) {
      var button = document.createElement("button");
      button.type = "button";
      button.id = "tab-" + n + "-" + i;
      button.textContent = block.dataset.label;
      if (block.dataset.status) button.dataset.status = block.dataset.status;
      button.setAttribute("role", "tab");
      block.id = "panel-" + n + "-" + i;
      block.setAttribute("role", "tabpanel");
      block.setAttribute("aria-labelledby", button.id);
      button.setAttribute("aria-controls", block.id);
      bar.appendChild(button);
      return button;
    });
    box.insertBefore(bar, box.firstChild);
    function show(i) {
      blocks.forEach(function (block, j) {
        block.hidden = j !== i;
        buttons[j].setAttribute("aria-selected", j === i ? "true" : "false");
        buttons[j].tabIndex = j === i ? 0 : -1;
      });
    }
    function find(label) {
      return blocks.findIndex(function (b) {
        return b.dataset.label === label;
      });
    }
    buttons.forEach(function (button, i) {
      button.addEventListener("click", function () {
        choose(button.textContent);
      });
      button.addEventListener("keydown", function (e) {
        var by = e.key === "ArrowRight" ? 1 : e.key === "ArrowLeft" ? -1 : 0;
        if (!by) return;
        e.preventDefault();
        var next = buttons[(i + by + buttons.length) % buttons.length];
        next.focus();
        choose(next.textContent);
      });
    });
    show(0);
    return { show: show, find: find };
  });
  function follow(label) {
    groups.forEach(function (g) {
      var i = g.find(label);
      if (i >= 0) g.show(i);
    });
  }
  function choose(label) {
    follow(label);
    try {
      localStorage.setItem("docs-tab", label);
    } catch (e) {}
  }
  try {
    follow(localStorage.getItem("docs-tab"));
  } catch (e) {}

  // copy buttons on code blocks
  document.querySelectorAll(".code .copy").forEach(function (button) {
    button.addEventListener("click", function () {
      var code = button.closest(".code").querySelector("code").innerText;
      navigator.clipboard.writeText(code).then(function () {
        button.textContent = "Copied";
        button.classList.add("done");
        setTimeout(function () {
          button.textContent = "Copy";
          button.classList.remove("done");
        }, 1600);
      });
    });
  });

  // the menu on small screens
  // (a scrim behind it; a click outside or Esc closes it and gives the focus back to the button)
  var menu = document.querySelector(".menu-btn");
  menu.setAttribute("aria-expanded", "false");
  menu.setAttribute("aria-controls", "sidebar");
  // (focus goes back to Menu when the menu is dismissed: Esc, the scrim; a click on another
  // control, such as Search, leaves the focus where that control put it)
  function setMenu(open, restoreFocus) {
    var was = document.body.classList.contains("nav-open");
    document.body.classList.toggle("nav-open", open);
    menu.setAttribute("aria-expanded", open ? "true" : "false");
    if (open && !was) {
      var current = document.querySelector(".sidebar a.on") || document.querySelector(".sidebar a");
      if (current) current.focus();
    } else if (!open && was && restoreFocus) {
      menu.focus();
    }
  }
  menu.addEventListener("click", function (e) {
    e.stopPropagation();
    setMenu(!document.body.classList.contains("nav-open"), true);
  });
  document.addEventListener("click", function (e) {
    if (document.body.classList.contains("nav-open") && !e.target.closest(".sidebar")) {
      setMenu(false, !e.target.closest("a, button, input"));
    }
  });
  document.addEventListener("keydown", function (e) {
    if (e.key === "Escape" && document.body.classList.contains("nav-open")) setMenu(false, true);
  });

  // the outline marks the section being read
  var links = Array.prototype.slice.call(document.querySelectorAll(".outline a"));
  if (links.length) {
    var targets = links
      .map(function (a) {
        return document.getElementById(decodeURIComponent(a.hash.slice(1)));
      })
      .filter(Boolean);
    var mark = function () {
      var current = targets[0];
      for (var i = 0; i < targets.length; i++) {
        if (targets[i].getBoundingClientRect().top < 120) current = targets[i];
      }
      links.forEach(function (a) {
        a.classList.toggle("on", current && a.hash === "#" + current.id);
      });
    };
    var queued = false;
    window.addEventListener(
      "scroll",
      function () {
        if (queued) return;
        queued = true;
        requestAnimationFrame(function () {
          queued = false;
          mark();
        });
      },
      { passive: true }
    );
    mark();
  }

  // the light on cards follows the pointer
  document.addEventListener(
    "pointermove",
    function (e) {
      var card = e.target.closest && e.target.closest(".card");
      if (!card) return;
      var r = card.getBoundingClientRect();
      card.style.setProperty("--mx", e.clientX - r.left + "px");
      card.style.setProperty("--my", e.clientY - r.top + "px");
    },
    { passive: true }
  );

  // ---------------------------------------------------------------- search

  var overlay = document.querySelector(".search");
  var input = overlay.querySelector("input");
  var list = overlay.querySelector(".search-results");
  var index = null;
  var results = [];
  var selected = 0;

  function load() {
    if (index) return Promise.resolve(index);
    return fetch(prefix + "search.json")
      .then(function (r) {
        return r.json();
      })
      .then(function (data) {
        index = data.map(function (d) {
          d.lt = d.t.toLowerCase();
          d.lh = d.h.toLowerCase();
          d.lx = d.x.toLowerCase();
          return d;
        });
        return index;
      });
  }
  function open() {
    overlay.hidden = false;
    input.value = "";
    list.innerHTML = "";
    input.focus();
    load();
  }
  function close() {
    overlay.hidden = true;
  }
  function esc(s) {
    return s.replace(/[&<>"]/g, function (c) {
      return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c];
    });
  }
  function highlight(text, words) {
    var html = esc(text);
    words.forEach(function (w) {
      if (w.length < 2) return;
      html = html.replace(new RegExp("(" + w.replace(/[.*+?^${}()|[\]\\]/g, "\\$&") + ")", "gi"), "<mark>$1</mark>");
    });
    return html;
  }
  // a snippet of the text around the first word found
  function snippet(text, words) {
    var lower = text.toLowerCase();
    var at = -1;
    words.forEach(function (w) {
      var i = lower.indexOf(w);
      if (i >= 0 && (at < 0 || i < at)) at = i;
    });
    if (at < 0) return text.slice(0, 160);
    var start = Math.max(0, at - 50);
    return (start ? "…" : "") + text.slice(start, start + 170) + (start + 170 < text.length ? "…" : "");
  }
  function search(q) {
    var words = q.toLowerCase().split(/\s+/).filter(Boolean);
    if (!words.length || !index) {
      results = [];
      list.innerHTML = "";
      return;
    }
    results = index
      .map(function (d) {
        var score = 0;
        for (var i = 0; i < words.length; i++) {
          var w = words[i];
          var s = 0;
          if (d.lh.indexOf(w) >= 0) s += d.lh.indexOf(w) === 0 ? 12 : 8;
          if (d.lt.indexOf(w) >= 0) s += 5;
          if (d.lx.indexOf(w) >= 0) s += 2;
          if (!s) return null;
          score += s;
        }
        if (!d.h) score += 1;
        return { d: d, score: score };
      })
      .filter(Boolean)
      .sort(function (a, b) {
        return b.score - a.score;
      })
      .slice(0, 12)
      .map(function (r) {
        return r.d;
      });
    selected = 0;
    if (!results.length) {
      list.innerHTML = '<div class="no-results">Nothing found for “' + esc(q) + "”.</div>";
      return;
    }
    // under their sections, in the order of each section's best match
    var sections = [];
    results.forEach(function (d) {
      if (sections.indexOf(d.g) < 0) sections.push(d.g);
    });
    var grouped = [];
    sections.forEach(function (g) {
      results.forEach(function (d) {
        if (d.g === g) grouped.push(d);
      });
    });
    results = grouped;
    list.innerHTML = results
      .map(function (d, i) {
        return (
          (i === 0 || results[i - 1].g !== d.g ? '<div class="result-group">' + esc(d.g) + "</div>" : "") +
          '<a class="result' + (i === 0 ? " on" : "") + '" href="' + prefix + d.u + '" style="animation-delay:' + i * 18 + 'ms">' +
          '<div class="where">' + esc(d.s) + "</div>" +
          '<div class="what">' + highlight(d.h || d.t, words) + "</div>" +
          '<div class="snip">' + highlight(snippet(d.x, words), words) + "</div></a>"
        );
      })
      .join("");
  }
  function move(by) {
    var items = list.querySelectorAll(".result");
    if (!items.length) return;
    items[selected].classList.remove("on");
    selected = (selected + by + items.length) % items.length;
    items[selected].classList.add("on");
    items[selected].scrollIntoView({ block: "nearest" });
  }

  document.querySelector(".search-btn").addEventListener("click", open);
  input.addEventListener("input", function () {
    var q = input.value;
    load().then(function () {
      if (input.value === q) search(q);
    });
  });
  input.addEventListener("keydown", function (e) {
    if (e.key === "ArrowDown") move(1);
    else if (e.key === "ArrowUp") move(-1);
    else if (e.key === "Enter") {
      var on = list.querySelector(".result.on");
      if (on) {
        close();
        location.href = on.href;
      }
    } else if (e.key === "Escape") close();
    else return;
    e.preventDefault();
  });
  overlay.addEventListener("mousedown", function (e) {
    if (e.target === overlay) close();
  });
  list.addEventListener("click", close);
  document.addEventListener("keydown", function (e) {
    var typing = e.target.closest && e.target.closest("input, textarea");
    if ((e.key === "/" && !typing) || (e.key === "k" && (e.metaKey || e.ctrlKey))) {
      e.preventDefault();
      open();
    } else if (e.key === "Escape" && !overlay.hidden) close();
  });
})();
