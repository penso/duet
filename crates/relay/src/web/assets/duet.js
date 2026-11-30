// duet's web pages: the read-only viewer and the host's page.
//
// Everything the relay sends is untrusted (terminal output, guest names
// and requests): it only ever reaches the page through textContent, and
// colors only through the style object, after checking they are #rrggbb.
'use strict';

(() => {
  const role = document.body.dataset.role;
  const base = location.pathname.replace(/\/+$/, '');
  const $ = (id) => document.getElementById(id);
  const HEX = /^#[0-9a-f]{6}$/;
  // Buttons wait this long after a question appears, so a tap meant for
  // something else cannot answer it.
  const ARM_MS = 600;
  const MODES = { 'read-only': 'read-only', ask: 'ask', auto: 'auto', bypass: 'bypass' };

  let source = null;
  let ended = false;

  const setStatus = (text) => { $('status').textContent = text; };

  const el = (tag, className, text) => {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined) node.textContent = text;
    return node;
  };

  const ago = (secs) => {
    if (secs < 5) return 'just now';
    if (secs < 60) return `${secs} s ago`;
    if (secs < 3600) return `${Math.floor(secs / 60)} min ago`;
    return `${Math.floor(secs / 3600)} h ago`;
  };

  const left = (secs) => {
    if (secs < 60) return 'ends in under a minute';
    if (secs < 3600) return `ends in ${Math.ceil(secs / 60)} min`;
    return `ends in ${Math.floor(secs / 3600)} h ${Math.ceil((secs % 3600) / 60)} min`;
  };

  function renderScreen(grid) {
    const screen = $('screen');
    const rows = document.createDocumentFragment();
    grid.rows.forEach((runs, index) => {
      const row = el('div', 'row');
      runs.forEach((run) => {
        const span = el('span', null, run.t);
        if (run.fg && HEX.test(run.fg)) span.style.color = run.fg;
        if (run.bg && HEX.test(run.bg)) span.style.backgroundColor = run.bg;
        for (const flag of run.s || '') {
          if ('biud'.includes(flag)) span.classList.add(`s-${flag}`);
        }
        row.appendChild(span);
      });
      if (grid.cursor && grid.cursor[0] === index) row.classList.add('cursor-row');
      rows.appendChild(row);
    });
    screen.replaceChildren(rows);
    // Fit the terminal's width to the page, down to a readable size; past
    // that it scrolls sideways.
    const width = screen.clientWidth - 16;
    const size = Math.max(7, Math.min(15, width / (Math.max(grid.cols, 20) * 0.62)));
    screen.style.fontSize = `${size.toFixed(1)}px`;
  }

  function renderSession(session) {
    $('mode').textContent = MODES[session.mode] || '';
    // A replay (`duet replay --serve`) never expires.
    $('expires').textContent =
      session.expires_secs === undefined ? '' : left(session.expires_secs);
    const conversation = $('conversation');
    const screen = $('screen');
    if (session.screen) {
      screen.hidden = false;
      conversation.hidden = true;
      renderScreen(session.screen);
    } else {
      screen.hidden = true;
      conversation.hidden = false;
      const atEnd = conversation.scrollTop + conversation.clientHeight >= conversation.scrollHeight - 8;
      conversation.textContent = session.conversation || '';
      if (atEnd) conversation.scrollTop = conversation.scrollHeight;
    }
  }

  async function post(path, body) {
    const response = await fetch(`${base}/${path}`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
      cache: 'no-store',
      credentials: 'omit',
      referrerPolicy: 'no-referrer',
    });
    if (!response.ok) throw new Error(`the relay answered ${response.status}`);
  }

  // Host page ---------------------------------------------------------

  const cards = new Map();
  const confirmed = new Set();

  function questionCard(question) {
    const item = el('li', 'question');
    item.appendChild(el('p', 'who', question.who));
    item.appendChild(el('p', 'text', question.text));
    const when = el('p', 'when');
    item.appendChild(when);
    const actions = el('div', 'actions');
    const allow = el('button', 'allow', 'Allow');
    const deny = el('button', 'deny', 'Deny');
    for (const [button, yes] of [[allow, true], [deny, false]]) {
      button.type = 'button';
      button.disabled = true;
      button.setAttribute('aria-label', `${yes ? 'Allow' : 'Deny'} this request from ${question.who}`);
      button.addEventListener('click', async () => {
        allow.disabled = true;
        deny.disabled = true;
        try {
          await post('answer', { id: question.id, allow: yes });
          when.textContent = yes ? 'Allowed, waiting for duet…' : 'Denied, waiting for duet…';
        } catch (error) {
          when.textContent = `Not sent: ${error.message}`;
          allow.disabled = false;
          deny.disabled = false;
        }
      });
      actions.appendChild(button);
    }
    item.appendChild(actions);
    setTimeout(() => { allow.disabled = false; deny.disabled = false; }, ARM_MS);
    return { item, when };
  }

  function renderQuestions(questions) {
    const list = $('questions');
    const open = new Set(questions.map((q) => q.id));
    for (const [id, card] of cards) {
      if (!open.has(id)) { card.item.remove(); cards.delete(id); }
    }
    for (const question of questions) {
      let card = cards.get(question.id);
      if (!card) {
        card = questionCard(question);
        cards.set(question.id, card);
        list.appendChild(card.item);
      }
      if (!card.when.textContent.startsWith('Allowed') && !card.when.textContent.startsWith('Denied')
        && !card.when.textContent.startsWith('Not sent')) {
        card.when.textContent = `asked ${ago(question.age_secs)}`;
      }
    }
    $('no-questions').hidden = questions.length > 0;
    document.title = questions.length ? `(${questions.length}) ${document.title.replace(/^\(\d+\) /, '')}`
      : document.title.replace(/^\(\d+\) /, '');
  }

  function renderNotes(notes) {
    const list = $('notes');
    list.replaceChildren(...notes.map((note) => {
      const item = el('li');
      item.appendChild(el('span', 'note', note.text));
      item.appendChild(el('span', 'when', ago(note.age_secs)));
      return item;
    }));
    // Say a note was drawn only while the page is in front of someone.
    if (document.visibilityState !== 'visible') return;
    for (const note of notes) {
      if (note.confirm !== undefined && !confirmed.has(note.confirm)) {
        confirmed.add(note.confirm);
        post('seen', { id: note.confirm }).catch(() => {});
      }
    }
  }

  function renderGuests(guests, locked) {
    const list = $('guests');
    list.replaceChildren(...guests.map((status) => {
      const guest = status;
      const item = el('li', 'guest');
      const info = el('div');
      info.appendChild(el('strong', null, guest.name));
      // Reviewers read and post notes, never type: say which is which.
      const role = guest.role === 'reviewer' ? 'reviewer · ' : '';
      info.appendChild(el('span', 'detail', ` ${role}${guest.client}, ${guest.id} · joined ${ago(status.joined_secs)}`));
      item.appendChild(info);
      const kick = el('button', 'kick', 'Remove');
      kick.type = 'button';
      kick.setAttribute('aria-label', `Remove guest ${guest.name} (${guest.id})`);
      kick.addEventListener('click', () => {
        if (!window.confirm(`Remove ${guest.name} (${guest.id})? They can join again unless you close the share to new guests.`)) return;
        post('command', { command: 'kick', guest: guest.id }).catch((error) => setStatus(error.message));
      });
      item.appendChild(kick);
      return item;
    }));
    $('no-guests').hidden = guests.length > 0;
    const lock = $('lock');
    lock.textContent = locked ? 'Open to new guests again' : 'Close to new guests';
    lock.dataset.locked = locked ? '1' : '';
    lock.setAttribute('aria-pressed', locked ? 'true' : 'false');
  }

  function renderModes(mode) {
    for (const button of document.querySelectorAll('[data-mode]')) {
      button.setAttribute('aria-pressed', button.dataset.mode === mode ? 'true' : 'false');
    }
  }

  function setupHost() {
    for (const button of document.querySelectorAll('[data-mode]')) {
      button.addEventListener('click', () => {
        const mode = button.dataset.mode;
        post('command', { command: 'set_mode', mode }).catch((error) => setStatus(error.message));
      });
    }
    $('lock').addEventListener('click', () => {
      const locked = !$('lock').dataset.locked;
      post('command', { command: 'lock', locked }).catch((error) => setStatus(error.message));
    });
    $('revoke').addEventListener('click', async () => {
      if (!window.confirm('Revoke this link? This page stops working; the share goes on.')) return;
      try {
        await post('revoke', {});
      } catch (error) {
        setStatus(error.message);
      }
    });
    // A hidden page cannot show anything: close the stream, so duet stops
    // counting this page, and open it again when it is in front.
    document.addEventListener('visibilitychange', () => {
      if (document.visibilityState === 'visible') connect();
      else disconnect();
    });
  }

  // Both pages --------------------------------------------------------

  function render(state) {
    if (role === 'host') {
      renderSession(state.session);
      renderModes(state.session.mode);
      renderQuestions(state.questions);
      renderNotes(state.notes);
      renderGuests(state.guests, state.session.locked);
    } else {
      renderSession(state);
    }
  }

  function disconnect() {
    if (source) {
      source.close();
      source = null;
    }
  }

  function end(reason) {
    ended = true;
    disconnect();
    setStatus(reason);
    for (const button of document.querySelectorAll('button')) button.disabled = true;
  }

  function connect() {
    if (ended || source) return;
    if (role === 'host' && document.visibilityState !== 'visible') return;
    setStatus('Connecting…');
    source = new EventSource(`${base}/events`);
    source.addEventListener('state', (event) => {
      setStatus(role === 'replay' ? 'Replay' : 'Live');
      backoff = 1000;
      try {
        render(JSON.parse(event.data));
      } catch (error) {
        setStatus(`Could not draw the session: ${error.message}`);
      }
    });
    source.addEventListener('end', (event) => end(String(event.data)));
    source.addEventListener('error', () => {
      if (source && source.readyState === EventSource.CLOSED) {
        disconnect();
        recover();
      } else {
        setStatus('Reconnecting…');
      }
    });
  }

  // The stream was refused: the link is gone, or the relay was busy (too
  // many pages open at once, say). Ask the page itself which, and retry
  // with a growing pause while the link still answers.
  let backoff = 1000;
  async function recover() {
    let status = 0;
    try {
      const response = await fetch(base, {
        cache: 'no-store',
        credentials: 'omit',
        headers: { Accept: 'text/html' },
        referrerPolicy: 'no-referrer',
      });
      status = response.status;
    } catch (error) {
      status = 0;
    }
    if (status === 404 || status === 403) {
      end('Disconnected: the share ended or this link no longer works.');
      return;
    }
    setStatus(`Reconnecting in ${Math.round(backoff / 1000)} s…`);
    setTimeout(connect, backoff);
    backoff = Math.min(backoff * 2, 15000);
  }

  if (role === 'host') setupHost();
  connect();
})();
