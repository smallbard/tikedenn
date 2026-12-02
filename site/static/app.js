// Jeton CSRF de la session (balise meta de base.html), à joindre en en-tête
// X-CSRF-Token à tout POST fait par fetch (htmx : voir base.html).
function tkdCsrf() {
  var m = document.querySelector('meta[name="csrf-token"]');
  return m ? m.content : '';
}

// Champs Markdown (description, critères d'acceptation) : onglets
// Preview / Edit, aperçu rendu par le serveur (POST /markdown) et graphes
// mermaid dessinés dans le navigateur. mermaid.min.js (~5 Mo) n'est chargé
// que si la page contient un graphe.
(function () {
  'use strict';

  var mermaidLoad = null;

  function loadMermaid() {
    if (!mermaidLoad) {
      mermaidLoad = new Promise(function (resolve, reject) {
        var s = document.createElement('script');
        s.src = '/static/mermaid.min.js';
        s.onload = function () {
          window.mermaid.initialize({ startOnLoad: false, securityLevel: 'strict', theme: 'dark' });
          resolve(window.mermaid);
        };
        s.onerror = function () {
          mermaidLoad = null;
          reject(new Error('Could not load mermaid'));
        };
        document.head.appendChild(s);
      });
    }
    return mermaidLoad;
  }

  function renderMermaid(root) {
    var nodes = root.querySelectorAll('pre.mermaid:not([data-processed])');
    if (!nodes.length) return;
    loadMermaid()
      .then(function (m) { return m.run({ nodes: nodes, suppressErrors: true }); })
      .catch(function (e) { console.error(e); });
  }

  function show(field, tab) {
    var preview = field.querySelector('.md-preview');
    var area = field.querySelector('textarea');
    field.querySelectorAll('.md-tab').forEach(function (b) {
      b.classList.toggle('active', b.dataset.tab === tab);
    });
    if (tab === 'edit') {
      preview.hidden = true;
      area.hidden = false;
      area.focus();
      return;
    }
    area.hidden = true;
    preview.hidden = false;
    var text = area.value;
    if (field.dataset.rendered === text) return;
    fetch('/markdown', {
      method: 'POST',
      headers: { 'Content-Type': 'application/x-www-form-urlencoded', 'X-CSRF-Token': tkdCsrf() },
      body: new URLSearchParams({ text: text })
    })
      .then(function (r) { return r.ok ? r.text() : Promise.reject(new Error(r.statusText)); })
      .then(function (html) {
        preview.innerHTML = html;
        field.dataset.rendered = text;
        renderMermaid(preview);
      })
      .catch(function (e) { preview.textContent = 'Preview failed: ' + e.message; });
  }

  document.addEventListener('click', function (e) {
    var tab = e.target.closest('.md-tab');
    if (tab) show(tab.closest('.md-field'), tab.dataset.tab);
  });

  document.addEventListener('DOMContentLoaded', function () {
    // L'aperçu initial correspond au texte enregistré.
    document.querySelectorAll('.md-field').forEach(function (f) {
      f.dataset.rendered = f.querySelector('textarea').value;
    });
    renderMermaid(document);
  });
  document.addEventListener('htmx:afterSwap', function (e) { renderMermaid(e.target); });
})();

// Tableau : au survol d'une carte, mise en évidence de ses dépendances
// (tâches qu'elle attend, transitivement) et des tâches qui l'attendent ;
// le reste est estompé. Délégation sur le document : le tableau est
// remplacé toutes les 20 s par htmx.
(function () {
  'use strict';

  var CLASSES = ['dep-focus', 'dep-up', 'dep-down'];

  function depsOf(card) {
    return (card.dataset.deps || '').split(/[\s,]+/).filter(Boolean);
  }

  // Parcours transitif depuis `start` ; `next(id)` donne les voisins.
  function walk(start, next) {
    var seen = {}, stack = next(start), out = [];
    while (stack.length) {
      var id = stack.pop();
      if (seen[id] || id === start) continue;
      seen[id] = true;
      out.push(id);
      stack = stack.concat(next(id));
    }
    return out;
  }

  function clear(board) {
    board.classList.remove('dep-hover');
    board.querySelectorAll('.dep-focus, .dep-up, .dep-down').forEach(function (c) {
      c.classList.remove.apply(c.classList, CLASSES);
    });
  }

  function highlight(card) {
    var board = card.closest('.board');
    if (!board) return;
    var cards = {}, dependents = {};
    board.querySelectorAll('.card.task[data-id]').forEach(function (c) {
      cards[c.dataset.id] = c;
      depsOf(c).forEach(function (d) { (dependents[d] = dependents[d] || []).push(c.dataset.id); });
    });
    var id = card.dataset.id;
    var up = walk(id, function (x) { return cards[x] ? depsOf(cards[x]) : []; });
    var down = walk(id, function (x) { return dependents[x] || []; });
    clear(board);
    var found = false;
    up.forEach(function (x) { if (cards[x]) { cards[x].classList.add('dep-up'); found = true; } });
    down.forEach(function (x) { if (cards[x]) { cards[x].classList.add('dep-down'); found = true; } });
    if (found) {
      card.classList.add('dep-focus');
      board.classList.add('dep-hover');
    }
  }

  document.addEventListener('mouseover', function (e) {
    var card = e.target.closest && e.target.closest('.board .card.task');
    if (card && !card.classList.contains('dep-focus')) highlight(card);
  });
  document.addEventListener('mouseout', function (e) {
    var card = e.target.closest && e.target.closest('.board .card.task');
    if (!card || (e.relatedTarget && card.contains(e.relatedTarget))) return;
    var board = card.closest('.board');
    if (board) clear(board);
  });
  // Pas de surbrillance pendant un glisser-déposer.
  document.addEventListener('dragstart', function (e) {
    var board = e.target.closest && e.target.closest('.board');
    if (board) clear(board);
  });
})();

// Page de diff : cartes récapitulatives et onglets « Complexity »,
// « Duplicated code », « Security (SAST) », « Diff » (onglet mémorisé dans
// l'ancre de l'URL) ; liens d'un élément vers son fichier dans le diff.
(function () {
  'use strict';

  function showTab(name) {
    var found = false;
    document.querySelectorAll('.tab-panel').forEach(function (p) {
      p.hidden = p.dataset.panel !== name;
      found = found || !p.hidden;
    });
    if (!found) return false;
    document.querySelectorAll('.tabs .tab, .q-card[data-tab]').forEach(function (b) {
      b.classList.toggle('active', b.dataset.tab === name);
    });
    return true;
  }

  // Le premier onglet est celui par défaut : pas d'ancre pour lui.
  function remember(name) {
    var first = document.querySelector('.tabs .tab');
    var url = location.pathname + location.search;
    history.replaceState(null, '', first && first.dataset.tab === name ? url : url + '#' + name);
  }

  document.addEventListener('click', function (e) {
    var tab = e.target.closest && e.target.closest('.tabs .tab, .q-card[data-tab]');
    if (tab) {
      e.preventDefault();
      if (showTab(tab.dataset.tab)) remember(tab.dataset.tab);
      return;
    }
    var link = e.target.closest && e.target.closest('a.goto-file');
    if (link) {
      var file = document.getElementById(link.getAttribute('href').slice(1));
      if (!file) return;
      e.preventDefault();
      showTab('diff');
      remember('diff');
      file.open = true;
      gotoLines(file, +link.dataset.line || 0, +link.dataset.end || 0);
      return;
    }
    // Ligne d'un tableau de qualité : déplie le code et les commentaires.
    var row = e.target.closest && e.target.closest('tr.q-row');
    if (row && !e.target.closest('a, button, input, textarea')) {
      var detail = row.nextElementSibling;
      if (!detail || !detail.classList.contains('q-detail')) return;
      detail.hidden = !detail.hidden;
      row.classList.toggle('open', !detail.hidden);
    }
  });

  // Fait défiler le diff du fichier jusqu'à la ligne `line` (première ligne
  // affichée à partir de celle-ci) et surligne les lignes line..end.
  function gotoLines(file, line, end) {
    var lines = file.querySelectorAll('.diff > span[data-n]');
    var target = null;
    document.querySelectorAll('.diff > span.flash').forEach(function (l) { l.classList.remove('flash'); });
    lines.forEach(function (l) {
      var n = +l.dataset.n;
      if (!target && n >= line) target = l;
      if (line && n >= line && n <= Math.max(end, line)) l.classList.add('flash');
    });
    (target || file).scrollIntoView({ block: target ? 'center' : 'start' });
  }

  document.addEventListener('DOMContentLoaded', function () {
    if (document.querySelector('.tabs .tab')) {
      showTab(location.hash.slice(1)) || showTab(document.querySelector('.tabs .tab').dataset.tab);
    }
  });
})();

// Liens « Diff » : le diff (fetch du dépôt, comparaison, analyses) peut être
// long. Il est calculé en arrière-plan pendant qu'une fenêtre affiche sa
// progression, avec un bouton Cancel ; la page s'ouvre une fois le diff
// prêt et reprend le résultat (`?job=`). Clic avec modificateur (nouvel
// onglet…) : navigation normale.
(function () {
  'use strict';

  var DIFF_PATH = /^\/tasks\/(\d+)\/diff$/;
  var POLL_MS = 400;
  var dialog = null;
  var current = null; // { href, task, job, timer, done }

  function ui() {
    if (dialog) return dialog;
    dialog = document.createElement('dialog');
    dialog.className = 'progress-dialog';
    dialog.innerHTML =
      '<h3>Computing the diff</h3>' +
      '<div class="progress" role="progressbar" aria-valuemin="0" aria-valuemax="100">' +
      '<div class="progress-bar"></div></div>' +
      '<p class="progress-info"><span class="progress-stage"></span><span class="progress-pct"></span></p>' +
      '<div class="progress-actions"><button type="button" class="cancel">Cancel</button></div>';
    dialog.querySelector('.cancel').addEventListener('click', function () { stop(true); });
    // Échap : annule aussi le calcul.
    dialog.addEventListener('cancel', function (e) { e.preventDefault(); stop(true); });
    document.body.appendChild(dialog);
    return dialog;
  }

  function update(percent, stage) {
    var d = ui();
    d.querySelector('.progress-bar').style.width = percent + '%';
    d.querySelector('.progress').setAttribute('aria-valuenow', percent);
    d.querySelector('.progress-stage').textContent = stage;
    d.querySelector('.progress-pct').textContent = percent + ' %';
  }

  function jobUrl(run) {
    return '/tasks/' + run.task + '/diff/jobs/' + encodeURIComponent(run.job);
  }

  // Ferme la fenêtre ; `cancel` : annule aussi le calcul côté serveur.
  function stop(cancel) {
    var run = current;
    current = null;
    if (dialog && dialog.open) dialog.close();
    if (!run) return;
    clearTimeout(run.timer);
    if (cancel && run.job && !run.done) fetch(jobUrl(run) + '/cancel', { method: 'POST', headers: { 'X-CSRF-Token': tkdCsrf() } }).catch(function () {});
  }

  // En cas de souci (réseau, calcul expiré…), navigation classique : la
  // page calcule alors le diff elle-même.
  function fallback(run) {
    if (current === run) location.href = run.href;
  }

  function poll(run) {
    fetch(jobUrl(run), { headers: { Accept: 'application/json' } })
      .then(function (r) { return r.ok ? r.json() : Promise.reject(new Error(r.status)); })
      .then(function (s) {
        if (current !== run) return;
        update(s.percent, s.stage);
        if (s.done) {
          run.done = true;
          location.href = run.href + '?job=' + encodeURIComponent(run.job);
        } else {
          run.timer = setTimeout(function () { poll(run); }, POLL_MS);
        }
      })
      .catch(function () { fallback(run); });
  }

  function start(href, task) {
    stop(true);
    var run = { href: href, task: task, job: null, timer: null, done: false };
    current = run;
    update(0, 'Starting…');
    ui().showModal();
    fetch('/tasks/' + task + '/diff/jobs', { method: 'POST', headers: { Accept: 'application/json', 'X-CSRF-Token': tkdCsrf() } })
      .then(function (r) { return r.ok ? r.json() : Promise.reject(new Error(r.status)); })
      .then(function (j) {
        if (current !== run) {
          // Annulé avant d'avoir reçu l'identifiant du calcul.
          if (j.job) fetch('/tasks/' + task + '/diff/jobs/' + encodeURIComponent(j.job) + '/cancel', { method: 'POST', headers: { 'X-CSRF-Token': tkdCsrf() } });
          return;
        }
        if (!j.job) return fallback(run);
        run.job = j.job;
        poll(run);
      })
      .catch(function () { fallback(run); });
  }

  document.addEventListener('click', function (e) {
    if (e.defaultPrevented || e.button !== 0 || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
    var a = e.target.closest && e.target.closest('a[href]');
    if (!a || a.target) return;
    var m = DIFF_PATH.exec(a.getAttribute('href'));
    if (!m) return;
    e.preventDefault();
    start(a.getAttribute('href'), m[1]);
  });

  // Page quittée pendant le calcul : il est annulé.
  window.addEventListener('pagehide', function () {
    var run = current;
    if (run && run.job && !run.done) navigator.sendBeacon(jobUrl(run) + '/cancel');
  });
  // Retour arrière vers une page restée en cache : plus de fenêtre ouverte.
  window.addEventListener('pageshow', function (e) {
    if (e.persisted) stop(false);
  });

  // Page du diff : retire `?job=` de l'URL (le résultat ne sert qu'une
  // fois ; un rechargement recalcule le diff).
  if (/[?&]job=/.test(location.search) && DIFF_PATH.test(location.pathname)) {
    history.replaceState(null, '', location.pathname + location.hash);
  }
})();
