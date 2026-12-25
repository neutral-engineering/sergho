// The page side of visual mode: `op` is one of enter, move, jump, swap, yank
// and exit. Returns [anchor, cursor, count, preview] after a change, [text]
// for a yank, and null when there is nothing to select.
//
// A block is a run of text with the same block-level container, so the blocks
// cover all visible text exactly once, in document order. A blank line made
// of two <br> also ends one.
//
// The highlight is our own boxes, not the page's Selection: Servo 0.5 never
// repaints text that leaves a selection, so it could only grow.
(op, a, b) => {
  const KEY = '__sergho_visual';
  const SKIP = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'TEXTAREA',
    'SELECT', 'IFRAME', 'OBJECT', 'VIDEO', 'AUDIO', 'CANVAS']);

  // Where a block is, from the boxes of elements: Servo's ranges give wrong
  // ones. A part of an element lies between the neighbours that set it apart.
  const boxOf = ({ el, before, after }) => {
    const box = el.getBoundingClientRect();
    let { top, bottom } = box;
    if (before) top = Math.max(top, before.getBoundingClientRect().bottom);
    if (after) bottom = Math.min(bottom, after.getBoundingClientRect().top);
    if (bottom <= top) ({ top, bottom } = box);
    return { top, bottom, left: box.left, right: box.right };
  };

  const scan = () => {
    const blocks = [];
    let run = null;
    // The last element that ended a run
    let divider = null;
    const addText = (node, el) => {
      const same = run && run.el === el;
      if (/\S/.test(node.data)) {
        if (!same) {
          const inside = divider && divider !== el && el.contains(divider);
          run = { el, first: node, before: inside ? divider : null, parts: [] };
          blocks.push(run);
        }
        run.last = node;
        run.after = null;
      } else if (!same) {
        return;
      }
      run.parts.push(node);
    };
    const divide = node => {
      if (run && !run.after && run.el.contains(node)) run.after = node;
    };
    const addBreak = (node, el) => {
      if (!run || run.el !== el) return;
      const last = run.parts.findLast(part =>
        part.localName === 'br' || /\S/.test(part.data));
      if (last.localName === 'br') {
        divide(last);
        divider = node;
        run = null;
      } else {
        run.parts.push(node);
      }
    };
    const walk = (parent, el, visible) => {
      for (let node = parent.firstChild; node; node = node.nextSibling) {
        if (node.nodeType === Node.TEXT_NODE) {
          if (visible) addText(node, el);
        } else if (node.nodeType !== Node.ELEMENT_NODE) {
          continue;
        } else if (node.localName === 'br') {
          addBreak(node, el);
        } else if (node.firstChild && !SKIP.has(node.tagName)
            && !node.classList.contains('__sergho_hint_badge')) {
          const { display, visibility } = getComputedStyle(node);
          if (display === 'none') continue;
          const inline = /^(inline|contents|ruby)/.test(display);
          if (!inline) divide(node);
          walk(node, inline ? el : node, visibility === 'visible');
          if (!inline) divider = node;
        }
      }
    };
    if (document.body) walk(document.body, document.body, true);

    return blocks.filter(({ el }) => {
      if (!el.getClientRects().length) return false;
      const { width, height, right } = el.getBoundingClientRect();
      // Text for screen readers only: off the page, or clipped to a pixel
      return right + scrollX > 0 && ((width > 1 && height > 1)
        || getComputedStyle(el).overflowX === 'visible');
    });
  };

  const textOf = block => {
    let pre = false;
    const text = block.parts.map(node => {
      if (node.localName === 'br') return '\n';
      const style = getComputedStyle(node.parentElement);
      if (/^(pre|break)/.test(style.whiteSpaceCollapse || style.whiteSpace)) {
        pre = true;
        return node.data;
      }
      return node.data.replace(/[ \t\r\n\f]+/g, ' ');
    }).join('');
    return pre ? text.replace(/^\n+|\s+$/g, '')
      : text.replace(/ +/g, ' ').replace(/ ?\n ?/g, '\n').trim();
  };

  const startAt = (blocks, x, y) => {
    const hit = x === undefined ? null : document.elementFromPoint(x, y);
    // The nearest to the mouse, if it is no further than the gap between two
    // paragraphs. The innermost of several comes last.
    let best = -1;
    let least = 24;
    let inView = -1;
    blocks.forEach((block, i) => {
      const { top, bottom, left, right } = boxOf(block);
      if (bottom <= 0 || top >= innerHeight) return;
      if (right <= 0 || left >= innerWidth) return;
      if (inView < 0) inView = i;
      // Not something covered by what is under the mouse
      if (!hit || !(block.el.contains(hit) || hit.contains(block.el))) return;
      const away = Math.max(top - y, y - bottom, left - x, x - right, 0);
      if (away <= least) {
        best = i;
        least = away;
      }
    });
    return Math.max(best < 0 ? inView : best, 0);
  };

  const reveal = (blocks, block) => {
    if (!block.before && !block.after) {
      block.el.scrollIntoView({
        block: 'nearest', inline: 'nearest', behavior: 'instant',
      });
      return;
    }
    // Only a part of its element
    const { top, bottom } = boxOf(block);
    const below = bottom - innerHeight;
    if (top < 0 && below < 0) {
      scrollBy({ top: bottom - top > innerHeight ? below : top, behavior: 'instant' });
    } else if (top > 0 && below > 0) {
      scrollBy({ top: Math.min(top, below), behavior: 'instant' });
    }
  };

  let state = window[KEY];
  const nearby = () => 1.5 * innerHeight;

  // Boxes for the selected blocks in view and somewhat beyond. They scroll with
  // the page.
  const draw = () => {
    const { blocks, layer } = state;
    if (!layer.isConnected) document.documentElement.appendChild(layer);
    const origin = layer.getBoundingClientRect();
    const boxes = document.createDocumentFragment();
    const from = Math.min(state.anchor, state.cursor);
    const to = Math.max(state.anchor, state.cursor);
    for (let i = from; i <= to; i++) {
      const { top, bottom, left, right } = boxOf(blocks[i]);
      if (right <= left) continue; // gone from the page since
      if (bottom < -nearby() || top > innerHeight + nearby()) continue;
      const box = document.createElement('span');
      box.style.cssText = 'position:absolute;pointer-events:none;'
        + 'background:rgba(252,194,27,0.35);'
        + (i === state.cursor ? 'outline:2px solid #fcc21b;' : '');
      box.style.left = `${left - origin.left}px`;
      box.style.top = `${top - origin.top}px`;
      box.style.width = `${right - left}px`;
      box.style.height = `${bottom - top}px`;
      boxes.appendChild(box);
    }
    layer.replaceChildren(boxes);
    state.drawnAt = scrollY;
  };
  const start = blocks => {
    const layer = document.createElement('span');
    layer.style.cssText =
      'position:absolute;left:0;top:0;z-index:2147483647;pointer-events:none;';
    let waiting = false;
    const moved = event => {
      const page = event.type === 'scroll' && event.target === document;
      if (waiting || (page && Math.abs(scrollY - state.drawnAt) < innerHeight)) {
        return;
      }
      waiting = true;
      requestAnimationFrame(() => {
        waiting = false;
        if (window[KEY] === state) draw();
      });
    };
    addEventListener('scroll', moved, true);
    addEventListener('resize', moved);
    // Something above may load late and push the text down.
    const resized = window.ResizeObserver && new ResizeObserver(() => {
      moved({ type: 'resize' });
    });
    if (resized) resized.observe(document.body);
    const stop = () => {
      removeEventListener('scroll', moved, true);
      removeEventListener('resize', moved);
      if (resized) resized.disconnect();
      layer.remove();
    };
    return { blocks, layer, stop };
  };
  const leave = () => {
    state.stop();
    delete window[KEY];
    requestAnimationFrame(() => {});
  };
  if (op === 'enter') {
    const blocks = scan();
    const scale = devicePixelRatio;
    const at = a === undefined ? startAt(blocks)
      : startAt(blocks, a / scale, b / scale);
    if (state) state.stop();
    state = window[KEY] = start(blocks);
    state.anchor = state.cursor = at;
  } else if (op === 'exit') {
    if (state) leave();
    return null;
  } else if (!state) {
    return null;
  }

  // The page may have changed since; keep our place in it.
  const gone = i => {
    const { first, last } = state.blocks[i];
    return !first.isConnected || !last.isConnected;
  };
  if (state.blocks.length && op !== 'enter'
      && (op === 'jump' || op === 'yank'
        || gone(state.anchor) || gone(state.cursor))) {
    const old = state.blocks;
    state.blocks = scan();
    const find = i => {
      const same = state.blocks.findIndex(({ first }) => first === old[i].first);
      return same >= 0 ? same : Math.min(i, state.blocks.length - 1);
    };
    state.anchor = find(state.anchor);
    state.cursor = find(state.cursor);
  }
  const { blocks } = state;
  if (!blocks.length) {
    leave();
    return null;
  }

  const last = blocks.length - 1;
  if (op === 'move') {
    state.cursor = Math.max(0, Math.min(last, state.cursor + a));
  } else if (op === 'jump') {
    state.cursor = a ? last : 0;
  } else if (op === 'swap') {
    [state.anchor, state.cursor] = [state.cursor, state.anchor];
  }
  if (op === 'yank') {
    const from = Math.min(state.anchor, state.cursor);
    const to = Math.max(state.anchor, state.cursor);
    let text = '';
    let before = null;
    for (const block of blocks.slice(from, to + 1)) {
      const row = block.el.closest('tr');
      const cell = block.el.closest('td, th');
      if (before) {
        const sameRow = row && row === before.row && cell !== before.cell;
        text += sameRow ? '\t' : '\n';
      }
      text += textOf(block);
      before = { row, cell };
    }
    leave();
    return [text.trimEnd()];
  }

  if (op !== 'enter') reveal(blocks, blocks[state.cursor]);
  draw();
  requestAnimationFrame(() => {});
  const preview = textOf(blocks[state.cursor]).replace(/\s+/g, ' ');
  return [state.anchor, state.cursor, blocks.length, preview.slice(0, 300)];
}
