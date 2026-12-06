// Bolt landing page behavior: scroll reveals, benchmark bars, copy button,
// and the mobile menu. Motion only runs when the visitor allows it; the
// html.anim class is added before paint in the layout head.
(function () {
  "use strict";

  var motionOK = document.documentElement.classList.contains("anim");

  // Reveal elements once when they scroll into view.
  function revealAll() {
    var els = document.querySelectorAll("[data-reveal], .bars");
    for (var i = 0; i < els.length; i++) {
      els[i].classList.add("in");
    }
  }

  if (motionOK && "IntersectionObserver" in window) {
    var observer = new IntersectionObserver(
      function (entries) {
        entries.forEach(function (entry) {
          if (entry.isIntersecting) {
            entry.target.classList.add("in");
            observer.unobserve(entry.target);
          }
        });
      },
      // A tall section can never reach 15% visibility in a short
      // viewport; 1% still waits for it to enter the page.
      { threshold: 0.01, rootMargin: "0px 0px -40px 0px" }
    );
    document.querySelectorAll("[data-reveal], .bars").forEach(function (el) {
      observer.observe(el);
    });
  } else {
    revealAll();
  }

  // Pause the infinite hero animations while they are off-screen so the
  // compositor does not keep redrawing them during scroll.
  if (motionOK && "IntersectionObserver" in window) {
    var animObserver = new IntersectionObserver(function (entries) {
      entries.forEach(function (entry) {
        entry.target.classList.toggle("anim-off", !entry.isIntersecting);
      });
    });
    document.querySelectorAll(".rings svg, .livewire").forEach(function (el) {
      animObserver.observe(el);
    });
  }

  // If the visitor switches to reduced motion after load, stop the
  // transitions and show everything immediately.
  var motionQuery = window.matchMedia
    ? window.matchMedia("(prefers-reduced-motion: reduce)")
    : null;
  function syncMotionPreference() {
    if (motionQuery && motionQuery.matches) {
      document.documentElement.classList.remove("anim");
      revealAll();
    }
  }
  if (motionQuery && motionQuery.addEventListener) {
    motionQuery.addEventListener("change", syncMotionPreference);
  }
  syncMotionPreference();

  // Copy the install command, with live feedback for assistive tech.
  // Every copy button on the page is wired; feedback is scoped to the
  // install pill that contains the button.
  document.querySelectorAll("[data-copy]").forEach(function (copyBtn) {
    var pill = copyBtn.closest(".install");
    var copyFeedback = pill
      ? pill.querySelector("[data-copy-feedback]")
      : document.querySelector("[data-copy-feedback]");
    var resetTimer = null;
    copyBtn.addEventListener("click", function () {
      var text = copyBtn.getAttribute("data-copy") || "";
      function done() {
        copyBtn.classList.add("copied");
        if (copyFeedback) {
          copyFeedback.textContent = "Copied";
          copyFeedback.classList.add("show");
        }
        window.clearTimeout(resetTimer);
        resetTimer = window.setTimeout(function () {
          copyBtn.classList.remove("copied");
          if (copyFeedback) {
            copyFeedback.classList.remove("show");
            copyFeedback.textContent = "";
          }
        }, 2000);
      }
      function failed() {
        if (copyFeedback) {
          copyFeedback.textContent = "Copy failed";
          copyFeedback.classList.add("show");
        }
        window.clearTimeout(resetTimer);
        resetTimer = window.setTimeout(function () {
          if (copyFeedback) {
            copyFeedback.classList.remove("show");
            copyFeedback.textContent = "";
          }
        }, 2000);
      }
      function fallback() {
        var ta = document.createElement("textarea");
        ta.value = text;
        ta.setAttribute("readonly", "");
        ta.style.position = "absolute";
        ta.style.left = "-9999px";
        document.body.appendChild(ta);
        ta.select();
        var copied = false;
        try {
          copied = document.execCommand("copy");
        } catch (err) {
          copied = false;
        }
        document.body.removeChild(ta);
        if (copied) {
          done();
        } else {
          failed();
        }
      }
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(done, fallback);
      } else {
        fallback();
      }
    });
  });

  // Framework tabs in the code comparison. Arrow keys move between tabs
  // (roving tabindex), panels swap instantly and animate only when motion
  // is allowed.
  var tablist = document.querySelector(".vs-tablist");
  if (tablist) {
    var tabs = Array.prototype.slice.call(
      tablist.querySelectorAll('[role="tab"]')
    );
    function activateTab(tab, focus) {
      tabs.forEach(function (t) {
        var selected = t === tab;
        t.setAttribute("aria-selected", selected ? "true" : "false");
        t.tabIndex = selected ? 0 : -1;
        var panel = document.getElementById(t.getAttribute("aria-controls"));
        if (!panel) return;
        if (selected) {
          panel.removeAttribute("hidden");
          if (motionOK) {
            panel.classList.remove("vs-enter");
            void panel.offsetWidth;
            panel.classList.add("vs-enter");
          }
        } else {
          panel.setAttribute("hidden", "");
          panel.classList.remove("vs-enter");
        }
      });
      if (focus) tab.focus();
    }
    tabs.forEach(function (tab, i) {
      tab.addEventListener("click", function () {
        activateTab(tab, false);
      });
      tab.addEventListener("keydown", function (e) {
        var idx = null;
        if (e.key === "ArrowRight") idx = (i + 1) % tabs.length;
        else if (e.key === "ArrowLeft") idx = (i - 1 + tabs.length) % tabs.length;
        else if (e.key === "Home") idx = 0;
        else if (e.key === "End") idx = tabs.length - 1;
        if (idx !== null) {
          e.preventDefault();
          activateTab(tabs[idx], true);
        }
      });
    });
  }

  // Mobile menu toggle.
  var menuBtn = document.querySelector("[data-menu-btn]");
  var mobileMenu = document.getElementById("mobile-menu");
  if (menuBtn && mobileMenu) {
    menuBtn.addEventListener("click", function () {
      var open = mobileMenu.hasAttribute("hidden");
      if (open) {
        mobileMenu.removeAttribute("hidden");
      } else {
        mobileMenu.setAttribute("hidden", "");
      }
      menuBtn.setAttribute("aria-expanded", open ? "true" : "false");
    });
    mobileMenu.querySelectorAll("a").forEach(function (link) {
      link.addEventListener("click", function () {
        mobileMenu.setAttribute("hidden", "");
        menuBtn.setAttribute("aria-expanded", "false");
      });
    });
  }
})();
