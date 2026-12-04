const navLinks = new Map([...document.querySelectorAll('nav a[href^="#"]')].map((link) => [link.hash.slice(1), link]));
const sectionSpy = new IntersectionObserver((entries) => {
  entries.forEach((entry) => {
    if (!entry.isIntersecting) return;
    navLinks.forEach((link) => link.removeAttribute('aria-current'));
    navLinks.get(entry.target.id)?.setAttribute('aria-current', 'location');
  });
}, { rootMargin: '-40% 0px -55% 0px' });
document.querySelectorAll('main > section').forEach((section) => sectionSpy.observe(section));

const videoButton = document.querySelector('.agent-video-play');
if (videoButton) {
  videoButton.addEventListener('click', () => {
    const video = document.createElement('video');
    video.controls = true;
    video.autoplay = true;
    video.playsInline = true;
    video.poster = videoButton.querySelector('img').getAttribute('src');
    video.setAttribute('aria-label', 'Slashmail agent demo');
    ['webm', 'mp4'].forEach((type) => {
      const source = document.createElement('source');
      source.src = `media/slashmail-agent-demo-2.${type}`;
      source.type = `video/${type}`;
      video.append(source);
    });
    const track = document.createElement('track');
    track.kind = 'captions';
    track.src = 'media/slashmail-agent-demo-2.vtt';
    track.srclang = 'en';
    track.label = 'English';
    track.default = true;
    video.append(track);
    videoButton.replaceWith(video);
    video.focus();
  });
}

const reducedMotionMedia = window.matchMedia('(prefers-reduced-motion: reduce)');
let animate = !reducedMotionMedia.matches;
const cancelled = Symbol('cancelled');

function pause(ms, player, run) {
  return new Promise((resolve, reject) => {
    window.setTimeout(() => (run === player.run ? resolve() : reject(cancelled)), ms);
  });
}

async function typeInto(element, prefixHtml, text, player, run) {
  element.classList.remove('is-pending');
  element.innerHTML = prefixHtml;
  const typed = document.createTextNode('');
  const caret = document.createElement('span');
  caret.className = 'cursor';
  element.append(typed, caret);
  await pause(380, player, run);
  const delay = Math.min(38, 2400 / text.length);
  for (const char of text) {
    typed.data += char;
    await pause(delay * (0.4 + Math.random() * 1.2), player, run);
  }
  await pause(260, player, run);
}

const galleryList = document.querySelector('.ga-list');
const galleryTabs = [...document.querySelectorAll('.ga-tab')];
const galleryPanels = galleryTabs.map((tab) => document.getElementById(tab.getAttribute('aria-controls')));
const galleryCopy = document.querySelector('.ga-copy');
const gallery = { run: 0 };

const gaOrientationMedia = window.matchMedia('(max-width: 900px)');
function syncGalleryOrientation() {
  if (!galleryList) return;
  galleryList.setAttribute('aria-orientation', gaOrientationMedia.matches ? 'horizontal' : 'vertical');
}
syncGalleryOrientation();
gaOrientationMedia.addEventListener('change', syncGalleryOrientation);

galleryPanels.forEach((panel) => {
  const code = panel.querySelector('.ga-cmd code');
  code.dataset.text = code.textContent;
  const out = panel.querySelector('.ga-out');
  const lines = out.textContent.split('\n');
  out.textContent = '';
  lines.forEach((line, index) => {
    const span = document.createElement('span');
    span.className = 'ga-line';
    span.textContent = line;
    out.append(span, index < lines.length - 1 ? '\n' : '');
  });
});

async function playGallery(index, moveFocus = false) {
  const run = ++gallery.run;
  galleryPanels.forEach((panel) => {
    const code = panel.querySelector('.ga-cmd code');
    code.textContent = code.dataset.text;
    panel.querySelectorAll('.is-pending').forEach((part) => part.classList.remove('is-pending'));
  });
  galleryTabs.forEach((tab, tabIndex) => {
    const selected = tabIndex === index;
    tab.setAttribute('aria-selected', String(selected));
    tab.tabIndex = selected ? 0 : -1;
    galleryPanels[tabIndex].hidden = !selected;
    if (selected && moveFocus) tab.focus();
  });
  galleryCopy.textContent = 'Copy command';
  if (!animate) return;

  const panel = galleryPanels[index];
  const code = panel.querySelector('.ga-cmd code');
  const parts = [...panel.querySelectorAll('.ga-line, .ga-dest')];
  parts.forEach((part) => part.classList.add('is-pending'));
  try {
    await typeInto(code, '', code.dataset.text, gallery, run);
    code.textContent = code.dataset.text;
    await pause(300, gallery, run);
    for (const part of parts) {
      part.classList.remove('is-pending');
      await pause(part.matches('.ga-dest') ? 200 : 55, gallery, run);
    }
  } catch (error) {
    if (error !== cancelled) throw error;
  }
}

galleryTabs.forEach((tab, index) => {
  tab.addEventListener('click', () => playGallery(index));
  tab.addEventListener('keydown', (event) => {
    let nextIndex;
    if (event.key === 'ArrowDown' || event.key === 'ArrowRight') {
      nextIndex = (index + 1) % galleryTabs.length;
    } else if (event.key === 'ArrowUp' || event.key === 'ArrowLeft') {
      nextIndex = (index - 1 + galleryTabs.length) % galleryTabs.length;
    } else if (event.key === 'Home') {
      nextIndex = 0;
    } else if (event.key === 'End') {
      nextIndex = galleryTabs.length - 1;
    } else {
      return;
    }
    event.preventDefault();
    playGallery(nextIndex, true);
  });
});

const galleryTerm = document.querySelector('.ga-term');
if (galleryTerm) {
  const galleryStarter = new IntersectionObserver(([entry]) => {
    if (!entry.isIntersecting) return;
    galleryStarter.disconnect();
    playGallery(galleryTabs.findIndex((tab) => tab.getAttribute('aria-selected') === 'true'));
  }, { threshold: 0.4 });
  galleryStarter.observe(galleryTerm);
}

if (galleryCopy) {
  galleryCopy.addEventListener('click', async () => {
    const command = document.querySelector('.ga-panel:not([hidden]) .ga-cmd code').dataset.text;
    try {
      await navigator.clipboard.writeText(command);
      galleryCopy.textContent = 'Copied';
    } catch {
      galleryCopy.textContent = 'Select the command';
    }
    window.setTimeout(() => { galleryCopy.textContent = 'Copy command'; }, 1600);
  });
}

const systemMap = document.querySelector('.system-map');
if (systemMap) {
  const mapPill = systemMap.querySelector('.map-fan .map-pill');
  const mapFolders = [...systemMap.querySelectorAll('.map-folders li')];
  const mapActors = [...systemMap.querySelectorAll('.map-actors button.map-actor')];
  const mapStatus = systemMap.querySelector('.map-status');
  let lockedActorIndex = null;

  function setMapActor(actor, index) {
    const isActive = Boolean(actor);
    systemMap.dataset.active = isActive ? String(index) : '';
    mapPill.textContent = isActive ? actor.dataset.command : 'commands';
    mapActors.forEach((btn, btnIndex) => {
      btn.setAttribute('aria-pressed', String(isActive && btnIndex === index));
    });
    mapFolders.forEach((folder, folderIndex) => {
      folder.classList.toggle('is-hit', isActive && folderIndex === Number(actor.dataset.folder));
    });
    if (mapStatus) {
      if (isActive) {
        const targetFolder = mapFolders[Number(actor.dataset.folder)]?.firstChild?.textContent?.trim() ?? 'INBOX';
        mapStatus.textContent = `Example command: slashmail ${actor.dataset.command}, highlights ${targetFolder}.`;
      } else {
        mapStatus.textContent = '';
      }
    }
  }

  mapActors.forEach((actor, index) => {
    actor.addEventListener('mouseenter', () => {
      if (lockedActorIndex === null) setMapActor(actor, index);
    });
    actor.addEventListener('focus', () => {
      if (lockedActorIndex === null) setMapActor(actor, index);
    });
    actor.addEventListener('click', () => {
      if (lockedActorIndex === index) {
        lockedActorIndex = null;
        setMapActor(null);
      } else {
        lockedActorIndex = index;
        setMapActor(actor, index);
      }
    });
  });
  systemMap.addEventListener('mouseleave', () => {
    if (lockedActorIndex === null) setMapActor(null);
  });
  systemMap.addEventListener('focusout', (event) => {
    if (lockedActorIndex === null && !systemMap.contains(event.relatedTarget)) setMapActor(null);
  });
}

const terminalShell = document.querySelector('.terminal-shell');
if (terminalShell) {
  const terminalState = terminalShell.querySelector('.terminal-state');
  const terminalPause = terminalShell.querySelector('.terminal-pause');
  const terminalTabs = [...document.querySelectorAll('.terminal-example-tab')];
  const terminalSlides = [...document.querySelectorAll('.terminal-slide')];
  const terminalSteps = '.terminal-command, .status-output, tr, .terminal-summary, .terminal-ready';
  const terminal = { run: 0 };
  let terminalIndex = 0;
  let terminalPaused = !animate;

  terminalSlides.forEach((slide) => {
    slide.querySelectorAll('.terminal-command').forEach((command) => {
      command.dataset.html = command.innerHTML;
      command.dataset.text = command.textContent.replace(/^\$\s*/, '');
    });
  });

  function setTerminalState(state) {
    terminalShell.dataset.state = state;
    terminalState.textContent = state;
  }

  function syncPauseButton() {
    terminalShell.classList.toggle('is-paused', terminalPaused);
    if (!terminalPause) return;
    terminalPause.hidden = !animate;
    terminalPause.setAttribute('aria-pressed', String(terminalPaused));
    terminalPause.textContent = terminalPaused ? 'Play' : 'Pause';
    terminalPause.setAttribute('aria-label', terminalPaused ? 'Play terminal examples' : 'Pause terminal examples');
  }

  function countUp(cell, run) {
    const target = Number(cell.dataset.value ??= cell.textContent);
    const start = performance.now();
    const step = (now) => {
      const t = run === terminal.run ? Math.min(1, (now - start) / 650) : 1;
      cell.textContent = Math.round(target * (1 - (1 - t) ** 3));
      if (t < 1) window.requestAnimationFrame(step);
    };
    window.requestAnimationFrame(step);
  }

  function resetSlidesToComplete() {
    terminalSlides.forEach((slide) => {
      slide.querySelectorAll('.terminal-command').forEach((command) => { command.innerHTML = command.dataset.html; });
      slide.querySelectorAll('.is-pending').forEach((part) => part.classList.remove('is-pending'));
    });
    terminalTabs.forEach((tab) => tab.classList.remove('is-counting'));
    setTerminalState('connected');
  }

  async function playTerminal(index, moveFocus = false) {
    const run = ++terminal.run;
    terminalIndex = index;
    resetSlidesToComplete();
    terminalTabs.forEach((tab, tabIndex) => {
      const selected = tabIndex === index;
      tab.setAttribute('aria-selected', String(selected));
      tab.tabIndex = selected ? 0 : -1;
      terminalSlides[tabIndex].hidden = !selected;
    });
    if (moveFocus) terminalTabs[index].focus();
    if (!animate || terminalPaused) return;

    const slide = terminalSlides[index];
    const steps = [...slide.querySelectorAll(terminalSteps)];
    steps.forEach((step) => step.classList.add('is-pending'));

    try {
      for (const step of steps) {
        if (step.matches('.terminal-command')) {
          setTerminalState('connected');
          await typeInto(step, '<span class="prompt">$</span> ', step.dataset.text, terminal, run);
          step.innerHTML = step.dataset.html;
          setTerminalState('running');
          await pause(380, terminal, run);
          continue;
        }
        step.classList.remove('is-pending');
        if (step.tagName === 'TR' && slide.id === 'terminal-slide-status') {
          step.querySelectorAll('td + td').forEach((cell) => countUp(cell, run));
        }
        await pause(80, terminal, run);
      }
      setTerminalState('connected');
      if (!terminalPaused && animate) {
        terminalTabs[index].classList.add('is-counting');
      }
    } catch (error) {
      if (error !== cancelled) throw error;
    }
  }

  if (terminalPause) {
    terminalPause.addEventListener('click', () => {
      terminalPaused = !terminalPaused;
      syncPauseButton();
      if (terminalPaused) {
        ++terminal.run;
        resetSlidesToComplete();
      } else {
        playTerminal(terminalIndex);
      }
    });
  }

  reducedMotionMedia.addEventListener('change', (event) => {
    animate = !event.matches;
    if (!animate) {
      terminalPaused = true;
      ++terminal.run;
      resetSlidesToComplete();
    }
    syncPauseButton();
  });

  terminalShell.addEventListener('animationend', (event) => {
    if (event.animationName === 'terminal-progress' && animate && !terminalPaused) {
      playTerminal((terminalIndex + 1) % terminalTabs.length);
    }
  });

  new IntersectionObserver(([entry]) => {
    terminalShell.classList.toggle('is-offscreen', !entry.isIntersecting);
  }).observe(terminalShell);

  terminalTabs.forEach((tab, index) => {
    tab.addEventListener('click', () => playTerminal(index));
    tab.addEventListener('keydown', (event) => {
      let nextIndex;
      if (event.key === 'ArrowRight') {
        nextIndex = (index + 1) % terminalTabs.length;
      } else if (event.key === 'ArrowLeft') {
        nextIndex = (index - 1 + terminalTabs.length) % terminalTabs.length;
      } else if (event.key === 'Home') {
        nextIndex = 0;
      } else if (event.key === 'End') {
        nextIndex = terminalTabs.length - 1;
      } else {
        return;
      }

      event.preventDefault();
      playTerminal(nextIndex, true);
    });
  });

  syncPauseButton();
  playTerminal(0);
}
