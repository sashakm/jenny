// Search over the index Zola builds (search_index.en.js, elasticlunr). No framework.
(function () {
  "use strict";

  var MAX_RESULTS = 8;

  function escape(text) {
    return text.replace(/[&<>"']/g, function (c) {
      return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c];
    });
  }

  // A short excerpt around the first term found in the body.
  function teaser(body, terms) {
    var lower = body.toLowerCase();
    var at = -1;
    for (var i = 0; i < terms.length && at < 0; i++) {
      at = lower.indexOf(terms[i].toLowerCase());
    }
    var start = Math.max(0, at - 60);
    var excerpt = body.substring(start, start + 160);
    return (start > 0 ? "…" : "") + escape(excerpt) + "…";
  }

  function init() {
    var input = document.getElementById("search");
    var list = document.getElementById("search-results");
    if (!input || !list || !window.elasticlunr || !window.searchIndex) {
      return;
    }
    var index = window.elasticlunr.Index.load(window.searchIndex);
    var options = { bool: "AND", expand: true, fields: { title: { boost: 2 }, description: { boost: 1 }, body: { boost: 1 } } };
    var timer;

    function show() {
      var term = input.value.trim();
      list.innerHTML = "";
      if (term.length < 2) {
        list.hidden = true;
        return;
      }
      var results = index.search(term, options).slice(0, MAX_RESULTS);
      if (results.length === 0) {
        list.innerHTML = '<li class="search__empty">Nothing found.</li>';
      }
      results.forEach(function (result) {
        var item = document.createElement("li");
        item.innerHTML =
          '<a href="' + escape(result.ref) + '">' + escape(result.doc.title || result.ref) + "</a>" +
          "<p>" + teaser(result.doc.body || "", term.split(/\s+/)) + "</p>";
        list.appendChild(item);
      });
      list.hidden = false;
    }

    input.addEventListener("input", function () {
      clearTimeout(timer);
      timer = setTimeout(show, 120);
    });
    input.addEventListener("keydown", function (event) {
      if (event.key === "Escape") {
        input.value = "";
        list.hidden = true;
      }
    });
    document.addEventListener("click", function (event) {
      if (!list.contains(event.target) && event.target !== input) {
        list.hidden = true;
      }
    });
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
