// Refreshes the blocks marked data-refresh with the HTML the server gives for that address.
(function () {
  document.querySelectorAll('[data-refresh]').forEach(function (el) {
    var url = el.getAttribute('data-refresh');
    var every = parseInt(el.getAttribute('data-every') || '5000', 10);
    function tick() {
      fetch(url, { credentials: 'same-origin', cache: 'no-store' })
        .then(function (r) {
          if (r.status === 401) { location.href = '/login'; return null; }
          return r.ok ? r.text() : null;
        })
        .then(function (t) {
          if (t === null) { setTimeout(tick, every * 2); return; }
          el.innerHTML = t;
          if (t.indexOf('data-final') < 0) setTimeout(tick, every);
        })
        .catch(function () { setTimeout(tick, every * 2); });
    }
    setTimeout(tick, every);
  });
})();
