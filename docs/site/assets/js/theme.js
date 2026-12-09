// Bolt docs theme behavior: color theme toggle, sidebar drawer and
// section collapse, TOC scroll-spy, code copy buttons, and search.
// No dependencies. Spatial motion is CSS-gated by prefers-reduced-motion.
(function () {
  "use strict";

  var root = document.documentElement;

  /* Color theme toggle. The initial theme is set before paint in
     head.html; here we only handle switching and persistence. */
  var toggle = document.querySelector("[data-theme-toggle]");
  if (toggle) {
    toggle.addEventListener("click", function () {
      var next = root.classList.contains("dark") ? "light" : "dark";
      root.classList.toggle("dark", next === "dark");
      root.dataset.theme = next;
      try {
        localStorage.setItem("bolt-theme", next);
      } catch (e) { /* storage unavailable: theme lasts for this page only */ }
    });
  }

  /* Sidebar drawer (mobile). */
  var sidebar = document.getElementById("sidebar");
  var openBtn = document.querySelector("[data-sidebar-toggle]");
  var closeBtn = document.querySelector("[data-sidebar-close]");
  var scrim = document.querySelector("[data-sidebar-scrim]");

  function setSidebar(open) {
    if (!sidebar) return;
    sidebar.classList.toggle("open", open);
    if (openBtn) openBtn.setAttribute("aria-expanded", String(open));
    if (scrim) scrim.hidden = !open;
    document.body.style.overflow = (open || (overlay && !overlay.hidden)) ? "hidden" : "";
    if (open && closeBtn) closeBtn.focus();
    if (!open && openBtn) openBtn.focus();
  }

  if (openBtn) {
    openBtn.addEventListener("click", function () {
      setSidebar(!sidebar.classList.contains("open"));
    });
  }
  if (closeBtn) {
    closeBtn.addEventListener("click", function () { setSidebar(false); });
  }
  if (scrim) {
    scrim.addEventListener("click", function () { setSidebar(false); });
  }
  document.addEventListener("keydown", function (e) {
    if (e.key === "Escape" && sidebar && sidebar.classList.contains("open") &&
        !(overlay && !overlay.hidden)) {
      setSidebar(false);
    }
  });

  /* Sidebar section collapse. */
  document.querySelectorAll("[data-side-toggle]").forEach(function (btn) {
    btn.addEventListener("click", function () {
      var list = btn.closest(".side-section").querySelector(".side-pages");
      var expanded = btn.getAttribute("aria-expanded") === "true";
      btn.setAttribute("aria-expanded", String(!expanded));
      if (list) list.hidden = expanded;
    });
  });

  /* Keep the active sidebar link in view. */
  var activeLink = document.querySelector(".side-link.active, .side-section-link.active");
  if (activeLink && sidebar) {
    var linkTop = activeLink.offsetTop;
    if (linkTop > sidebar.clientHeight * 0.7) {
      sidebar.scrollTop = linkTop - sidebar.clientHeight * 0.4;
    }
  }

  /* TOC scroll-spy. */
  var tocLinks = document.querySelectorAll("[data-toc] a[href^='#']");
  if (tocLinks.length && "IntersectionObserver" in window) {
    var byId = {};
    tocLinks.forEach(function (a) {
      byId[decodeURIComponent(a.getAttribute("href").slice(1))] = a;
    });
    var spy = new IntersectionObserver(
      function (entries) {
        entries.forEach(function (entry) {
          if (entry.isIntersecting) {
            tocLinks.forEach(function (a) { a.classList.remove("active"); });
            var link = byId[entry.target.id];
            if (link) link.classList.add("active");
          }
        });
      },
      { rootMargin: "-80px 0px -70% 0px" }
    );
    Object.keys(byId).forEach(function (id) {
      var el = document.getElementById(id);
      if (el) spy.observe(el);
    });
  }

  /* Code copy buttons. */
  document.querySelectorAll("[data-code-copy]").forEach(function (btn) {
    var label = btn.querySelector(".code-copy-label");
    var timer = null;
    btn.addEventListener("click", function () {
      var block = btn.closest(".code-block");
      var code = block ? block.querySelector("pre code") : null;
      if (!code) return;
      var text = code.innerText;
      function done() {
        btn.classList.add("copied");
        if (label) label.textContent = "Copied";
        window.clearTimeout(timer);
        timer = window.setTimeout(function () {
          btn.classList.remove("copied");
          if (label) label.textContent = "Copy";
        }, 2000);
      }
      function failed() {
        btn.classList.remove("copied");
        if (label) label.textContent = "Copy failed";
        window.clearTimeout(timer);
        timer = window.setTimeout(function () {
          if (label) label.textContent = "Copy";
        }, 2000);
      }
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(done, function () {
          if (fallbackCopy(text)) done(); else failed();
        });
      } else {
        if (fallbackCopy(text)) done(); else failed();
      }
    });
  });

  function fallbackCopy(text) {
    var previousFocus = document.activeElement;
    var ta = document.createElement("textarea");
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "absolute";
    ta.style.left = "-9999px";
    document.body.appendChild(ta);
    ta.select();
    var copied = false;
    try { copied = document.execCommand("copy"); } catch (e) { copied = false; }
    document.body.removeChild(ta);
    if (previousFocus && previousFocus.focus) previousFocus.focus();
    return copied;
  }

  /* Search dialog. Index is generated by Hugo at /search.json. */
  var overlay = document.querySelector("[data-search-overlay]");
  var input = document.querySelector("[data-search-input]");
  var resultsEl = document.querySelector("[data-search-results]");
  var emptyEl = document.querySelector("[data-search-empty]");
  var hintEl = document.querySelector("[data-search-hint]");
  var openSearchBtns = document.querySelectorAll("[data-search-open]");
  var closeSearchBtn = document.querySelector("[data-search-close]");
  var index = null;
  var indexPromise = null;
  var indexFailed = false;
  var activeIdx = -1;
  var lastFocus = null;

  function loadIndex() {
    if (index) return Promise.resolve(index);
    if (!indexPromise) {
      var meta = document.querySelector('meta[name="search-index"]');
      var url = meta ? meta.getAttribute("content") : "/search.json";
      indexPromise = fetch(url)
        .then(function (r) { return r.json(); })
        .then(function (data) { index = data; indexFailed = false; return data; })
        .catch(function () {
          // Leave `index` null so the next open or keystroke retries.
          indexPromise = null;
          indexFailed = true;
          return [];
        });
    }
    return indexPromise;
  }

  function openSearch() {
    if (!overlay) return;
    lastFocus = document.activeElement;
    overlay.hidden = false;
    document.body.style.overflow = "hidden";
    loadIndex();
    if (input) {
      input.value = "";
      renderResults([]);
      input.focus();
    }
  }

  function closeSearch() {
    if (!overlay) return;
    overlay.hidden = true;
    document.body.style.overflow = (sidebar && sidebar.classList.contains("open")) ? "hidden" : "";
    if (lastFocus && lastFocus.focus) lastFocus.focus();
  }

  openSearchBtns.forEach(function (b) {
    b.addEventListener("click", openSearch);
  });

  /* Deep link: /docs/.../#search opens the dialog on load. */
  if (window.location.hash === "#search") {
    openSearch();
  }
  if (closeSearchBtn) closeSearchBtn.addEventListener("click", closeSearch);
  if (overlay) {
    overlay.addEventListener("click", function (e) {
      if (e.target === overlay) closeSearch();
    });
  }

  document.addEventListener("keydown", function (e) {
    var tag = (e.target && e.target.tagName) || "";
    var typing = tag === "INPUT" || tag === "TEXTAREA" || e.target.isContentEditable;
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
      e.preventDefault();
      if (overlay && overlay.hidden) openSearch();
    } else if (e.key === "/" && !typing) {
      e.preventDefault();
      if (overlay && overlay.hidden) openSearch();
    } else if (e.key === "Escape" && overlay && !overlay.hidden) {
      closeSearch();
    } else if (e.key === "Tab" && overlay && !overlay.hidden) {
      // aria-modal does not trap Tab by itself; keep focus inside the
      // dialog while it is open.
      var focusable = overlay.querySelectorAll(
        'input, button, a[href]:not([tabindex="-1"]), [tabindex]:not([tabindex="-1"])'
      );
      if (!focusable.length) return;
      var first = focusable[0];
      var last = focusable[focusable.length - 1];
      if (e.shiftKey && document.activeElement === first) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && document.activeElement === last) {
        e.preventDefault();
        first.focus();
      }
    }
  });

  function escapeHtml(s) {
    return s.replace(/[&<>"']/g, function (c) {
      return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c];
    });
  }

  function escapeRegex(value) {
    return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  }

  function highlight(text, terms) {
    var unique = [];
    terms.forEach(function (t) {
      if (t && unique.indexOf(t) === -1) unique.push(t);
    });
    if (!unique.length) return escapeHtml(text);
    // Match in the original text and escape each slice separately.
    // Matching against already-escaped HTML lets a term match letters
    // inside an entity such as `&amp;` and corrupt it.
    unique.sort(function (a, b) { return b.length - a.length; });
    var re = new RegExp(
      "(" + unique.map(escapeRegex).join("|") + ")",
      "ig"
    );
    var out = "";
    var last = 0;
    var m;
    while ((m = re.exec(text)) !== null) {
      out += escapeHtml(text.slice(last, m.index));
      out += "<mark>" + escapeHtml(m[0]) + "</mark>";
      last = m.index + m[0].length;
      if (m[0].length === 0) re.lastIndex++;
    }
    out += escapeHtml(text.slice(last));
    return out;
  }

  function snippet(content, terms) {
    var lower = content.toLowerCase();
    var pos = -1;
    terms.forEach(function (t) {
      var i = lower.indexOf(t);
      if (i >= 0 && (pos < 0 || i < pos)) pos = i;
    });
    if (pos < 0) pos = 0;
    var start = Math.max(0, pos - 60);
    var text = content.slice(start, start + 180).replace(/\s+/g, " ").trim();
    if (start > 0) text = "..." + text;
    if (start + 180 < content.length) text += "...";
    return text;
  }

  function search(query) {
    var terms = query.toLowerCase().split(/\s+/).filter(Boolean);
    if (!terms.length || !index) return [];
    var scored = [];
    index.forEach(function (item) {
      var title = item.title.toLowerCase();
      var content = (item.content || "").toLowerCase();
      var score = 0;
      var ok = true;
      terms.forEach(function (t) {
        if (title.indexOf(t) >= 0) score += 10;
        else if (content.indexOf(t) >= 0) score += 1;
        else ok = false;
      });
      if (ok) scored.push({ item: item, score: score });
    });
    scored.sort(function (a, b) { return b.score - a.score; });
    return scored.slice(0, 12).map(function (s) { return s.item; });
  }

  function renderResults(items) {
    if (!resultsEl) return;
    resultsEl.innerHTML = "";
    activeIdx = items.length ? 0 : -1;
    if (input) {
      input.setAttribute("aria-expanded", items.length ? "true" : "false");
      input.setAttribute("aria-activedescendant", items.length ? "search-result-0" : "");
    }
    if (emptyEl) {
      emptyEl.hidden = !(input && input.value.trim() && !items.length);
      emptyEl.textContent = indexFailed
        ? "Search index failed to load. Check your connection and try again."
        : "No results. Try a different term.";
    }
    if (hintEl) hintEl.hidden = !!(input && input.value.trim());
    var terms = input ? input.value.toLowerCase().split(/\s+/).filter(Boolean) : [];
    items.forEach(function (item, i) {
      var li = document.createElement("li");
      li.className = "search-result";
      li.id = "search-result-" + i;
      li.setAttribute("role", "option");
      li.setAttribute("aria-selected", i === activeIdx ? "true" : "false");
      var a = document.createElement("a");
      a.href = item.url;
      a.tabIndex = -1;
      var html = "";
      if (item.section) {
        html += '<span class="search-result-section">' + escapeHtml(item.section) + "</span>";
      }
      html += '<span class="search-result-title">' + highlight(item.title, terms) + "</span>";
      var snip = item.summary || snippet(item.content || "", terms);
      if (snip) {
        html += '<span class="search-result-snippet">' + highlight(snip, terms) + "</span>";
      }
      a.innerHTML = html;
      li.appendChild(a);
      resultsEl.appendChild(li);
    });
  }

  function setActive(idx) {
    var items = resultsEl ? resultsEl.children : [];
    if (!items.length) return;
    activeIdx = Math.max(0, Math.min(idx, items.length - 1));
    for (var i = 0; i < items.length; i++) {
      items[i].setAttribute("aria-selected", i === activeIdx ? "true" : "false");
    }
    if (input) input.setAttribute("aria-activedescendant", "search-result-" + activeIdx);
    items[activeIdx].scrollIntoView({ block: "nearest" });
  }

  /* Ring syntax highlighting. Chroma's Ring lexer only colors a few
     keywords, so ring blocks are re-tokenized here. Only the spans
     change: textContent (and therefore the copy button) is untouched. */
  var RING_KEYWORDS = {};
  ("again and but bye call case catch class def do done else elseif end " +
   "exit for foreach from func function get give if import in load loop " +
   "new next not off ok on or other package private put return see step " +
   "switch to try while break continue endfunc endclass endpackage " +
   "endif endfor endwhile endswitch endtry endfunction " +
   "this self super main init operator true false null").split(" ").forEach(function (w) {
    RING_KEYWORDS[w] = true;
  });

  function ringEscape(s) {
    return s.replace(/[&<>"]/g, function (c) {
      return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c];
    });
  }

  function ringSpan(cls, text) {
    return '<span class="' + cls + '">' + ringEscape(text) + "</span>";
  }

  function highlightRing(src) {
    var out = "";
    var i = 0;
    var n = src.length;
    function isIdStart(c) { return /[A-Za-z_]/.test(c); }
    function isIdChar(c) { return /[A-Za-z0-9_]/.test(c); }
    while (i < n) {
      var c = src.charAt(i);
      var next = i + 1 < n ? src.charAt(i + 1) : "";
      /* Comments: # or // to end of line, block comments with slashes. */
      if (c === "#" || (c === "/" && next === "/")) {
        var eol = src.indexOf("\n", i);
        if (eol < 0) eol = n;
        out += ringSpan("tok-com", src.slice(i, eol));
        i = eol;
        continue;
      }
      if (c === "/" && next === "*") {
        var cend = src.indexOf("*/", i + 2);
        cend = cend < 0 ? n : cend + 2;
        out += ringSpan("tok-com", src.slice(i, cend));
        i = cend;
        continue;
      }
      /* Strings: double, single, backtick. Ring strings have no
         backslash escapes and may span lines. */
      if (c === '"' || c === "'" || c === "`") {
        var close = src.indexOf(c, i + 1);
        close = close < 0 ? n : close + 1;
        out += ringSpan("tok-str", src.slice(i, close));
        i = close;
        continue;
      }
      /* Numbers */
      if (/[0-9]/.test(c)) {
        var m = /^[0-9][0-9_]*(\.[0-9]+)?([eE][+-]?[0-9]+)?/.exec(src.slice(i));
        out += ringSpan("tok-num", m[0]);
        i += m[0].length;
        continue;
      }
      /* $variables and @DSL methods */
      if ((c === "$" || c === "@") && isIdStart(next)) {
        var j = i + 1;
        while (j < n && isIdChar(src.charAt(j))) j++;
        out += ringSpan(c === "$" ? "tok-var" : "tok-dsl", src.slice(i, j));
        i = j;
        continue;
      }
      /* :symbol keys */
      if (c === ":" && isIdStart(next)) {
        var k = i + 1;
        while (k < n && isIdChar(src.charAt(k))) k++;
        out += ringSpan("tok-sym", src.slice(i, k));
        i = k;
        continue;
      }
      /* Identifiers: keywords, class names, function calls */
      if (isIdStart(c)) {
        var p = i;
        while (p < n && isIdChar(src.charAt(p))) p++;
        var word = src.slice(i, p);
        var q = p;
        while (q < n && (src.charAt(q) === " " || src.charAt(q) === "\t")) q++;
        if (RING_KEYWORDS[word.toLowerCase()]) {
          out += ringSpan("tok-kw", word);
        } else if (/[A-Z]/.test(word.charAt(0))) {
          out += ringSpan("tok-cls", word);
        } else if (src.charAt(q) === "(") {
          out += ringSpan("tok-fn", word);
        } else {
          out += ringEscape(word);
        }
        i = p;
        continue;
      }
      /* Operators: runs of operator characters */
      if ("+-*/%=<>!&|^~?".indexOf(c) >= 0) {
        var r = i;
        while (r < n && "+-*/%=<>!&|^~?".indexOf(src.charAt(r)) >= 0) r++;
        out += ringSpan("tok-op", src.slice(i, r));
        i = r;
        continue;
      }
      /* Punctuation */
      if ("()[]{},;.:".indexOf(c) >= 0) {
        out += ringSpan("tok-punc", c);
        i++;
        continue;
      }
      out += ringEscape(c);
      i++;
    }
    return out;
  }

  document.querySelectorAll("code.language-ring").forEach(function (code) {
    code.innerHTML = highlightRing(code.textContent);
  });

  if (input) {
    input.addEventListener("input", function () {
      loadIndex().then(function () {
        renderResults(search(input.value));
      });
    });
    input.addEventListener("keydown", function (e) {
      if (e.key === "ArrowDown") {
        e.preventDefault();
        setActive(activeIdx + 1);
      } else if (e.key === "ArrowUp") {
        e.preventDefault();
        setActive(activeIdx - 1);
      } else if (e.key === "Enter") {
        var items = resultsEl ? resultsEl.children : [];
        if (activeIdx >= 0 && items[activeIdx]) {
          var link = items[activeIdx].querySelector("a");
          if (link) window.location.href = link.getAttribute("href");
        }
      }
    });
  }
})();
