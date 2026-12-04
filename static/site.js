const copyTimers = new WeakMap();
const usedCopyLabels = new Map();

function resetCopyButton(button) {
  button.classList.remove('is-copied', 'copy-failed');
  button.textContent = 'Copy';
}

function scheduleCopyReset(button, label) {
  window.clearTimeout(copyTimers.get(button));
  copyTimers.set(button, window.setTimeout(() => {
    resetCopyButton(button);
    button.setAttribute('aria-label', label);
  }, 1600));
}

function buildCopyLabel(block) {
  const heading = block.closest('.setup-step, .tutorial-step')?.querySelector('h2, h3')?.textContent.trim() || 'Install';
  const runner = block.closest('.runner-block')?.querySelector('.runner-label')?.textContent.trim();
  const raw = (block.querySelector('code')?.textContent ?? block.textContent).trim();
  const firstLine = raw.split(/\r?\n/)[0].replace(/\s+/g, ' ').trim();
  const preview = firstLine.length > 40 ? `${firstLine.slice(0, 37)}...` : firstLine;
  const scope = runner ? `${heading} (${runner})` : heading;
  const base = preview ? `Copy ${scope} snippet: ${preview}` : `Copy ${scope} command`;
  const count = (usedCopyLabels.get(base) ?? 0) + 1;
  usedCopyLabels.set(base, count);
  return count > 1 ? `${base} (${count})` : base;
}

document.querySelectorAll('pre.copy-block').forEach((block) => {
  block.removeAttribute('role');
  block.removeAttribute('tabindex');
  block.removeAttribute('aria-label');
  block.removeAttribute('title');

  const label = buildCopyLabel(block);
  const wrap = block.parentElement?.classList.contains('copy-block-wrap')
    ? block.parentElement
    : document.createElement('div');

  if (!wrap.classList.contains('copy-block-wrap')) {
    wrap.className = 'copy-block-wrap';
    block.parentNode.insertBefore(wrap, block);
    wrap.append(block);
  }

  let button = wrap.querySelector('.copy-block-btn');
  if (!button) {
    button = document.createElement('button');
    button.type = 'button';
    button.className = 'copy-block-btn';
    button.textContent = 'Copy';
    wrap.append(button);
  }
  button.setAttribute('aria-label', label);

  button.addEventListener('click', async () => {
    const text = (block.querySelector('code')?.textContent ?? block.textContent).trim();
    resetCopyButton(button);
    try {
      await navigator.clipboard.writeText(text);
      button.classList.add('is-copied');
      button.textContent = 'Copied';
      button.setAttribute('aria-label', `Copied: ${label}`);
    } catch {
      button.classList.add('copy-failed');
      button.textContent = 'Try again';
      button.setAttribute('aria-label', `Could not copy: ${label}`);
    }
    scheduleCopyReset(button, label);
  });
});

const toTop = document.querySelector('.to-top');
if (toTop) {
  const toggleToTop = () => toTop.classList.toggle('is-visible', window.scrollY > 900);
  window.addEventListener('scroll', toggleToTop, { passive: true });
  toggleToTop();
}

const hoverMedia = window.matchMedia('(hover: hover)');
const mobileNavMedia = window.matchMedia('(max-width: 940px)');

document.querySelectorAll('.nav-menu').forEach((menu) => {
  const button = menu.querySelector('.nav-menu-button');
  if (!button) return;

  const setOpen = (open) => {
    button.setAttribute('aria-expanded', String(open));
    menu.classList.toggle('is-open', open);
  };

  button.addEventListener('click', () => {
    const nextOpen = button.getAttribute('aria-expanded') !== 'true';
    if (nextOpen) {
      delete menu.dataset.dismissed;
    } else {
      menu.dataset.dismissed = 'true';
    }
    setOpen(nextOpen);
  });
  menu.addEventListener('mouseenter', () => {
    if (!hoverMedia.matches || mobileNavMedia.matches) return;
    delete menu.dataset.dismissed;
    setOpen(true);
  });
  menu.addEventListener('mouseleave', () => {
    if (!hoverMedia.matches || mobileNavMedia.matches) return;
    delete menu.dataset.dismissed;
    setOpen(false);
  });
  menu.addEventListener('keydown', (event) => {
    if (event.key !== 'Escape') return;
    const wasOpen = menu.classList.contains('is-open') || (hoverMedia.matches && menu.matches(':hover'));
    if (!wasOpen) return;
    event.stopPropagation();
    menu.dataset.dismissed = 'true';
    setOpen(false);
    button.focus();
  });
  menu.addEventListener('focusout', (event) => {
    if (!menu.contains(event.relatedTarget)) setOpen(false);
  });
  menu.querySelectorAll('a').forEach((link) => link.addEventListener('click', () => setOpen(false)));
  document.addEventListener('click', (event) => {
    if (!menu.contains(event.target)) setOpen(false);
  });
});

const navToggle = document.querySelector('.nav-toggle');
const primaryNavLinks = document.getElementById('primary-nav-links');
const headerNav = navToggle?.closest('nav');

if (navToggle && primaryNavLinks && headerNav) {
  const setMobileOpen = (open) => {
    navToggle.setAttribute('aria-expanded', String(open));
    primaryNavLinks.classList.toggle('is-open', open);
  };

  navToggle.addEventListener('click', () => {
    setMobileOpen(navToggle.getAttribute('aria-expanded') !== 'true');
  });
  headerNav.addEventListener('keydown', (event) => {
    if (event.key !== 'Escape' || !primaryNavLinks.classList.contains('is-open')) return;
    setMobileOpen(false);
    navToggle.focus();
  });
  headerNav.addEventListener('focusout', (event) => {
    if (!headerNav.contains(event.relatedTarget)) setMobileOpen(false);
  });
  primaryNavLinks.querySelectorAll('a').forEach((link) => {
    link.addEventListener('click', () => setMobileOpen(false));
  });
  document.addEventListener('click', (event) => {
    if (!headerNav.contains(event.target)) setMobileOpen(false);
  });
  mobileNavMedia.addEventListener('change', (event) => {
    if (!event.matches) setMobileOpen(false);
  });
}
