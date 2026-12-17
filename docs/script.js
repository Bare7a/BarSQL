// A saved theme wins. Otherwise follow the system setting until the visitor picks one.
function setUpTheme() {
  const root = document.documentElement;
  // Each page's inline head script reads it before the first paint.
  const KEY = "barsql-theme";

  const chosen = () => {
    try {
      const theme = localStorage.getItem(KEY);
      return theme === "light" || theme === "dark" ? theme : null;
    } catch {
      return null;
    }
  };

  document.getElementById("theme-toggle").addEventListener("click", () => {
    const next = root.dataset.theme === "dark" ? "light" : "dark";
    root.dataset.theme = next;
    try {
      localStorage.setItem(KEY, next);
    } catch {}
  });

  matchMedia("(prefers-color-scheme: light)").addEventListener("change", (event) => {
    if (!chosen()) root.dataset.theme = event.matches ? "light" : "dark";
  });
}

function detectOS() {
  const ua = navigator.userAgent;
  const platform = navigator.userAgentData?.platform || navigator.platform || "";
  const mobile = /Android|iPhone|iPad|iPod/i.test(ua) || (/Mac/i.test(platform) && navigator.maxTouchPoints > 1);
  if (mobile) return null;
  if (/Mac/i.test(platform) || /Macintosh/.test(ua)) return "macos";
  if (/Win/i.test(platform) || /Windows/.test(ua)) return "windows";
  if (/Linux|X11/i.test(`${platform} ${ua}`)) return "linux";
  return null;
}

// Chromium's user agent says x86_64 on every Linux, so its client hints come first.
async function onArm() {
  try {
    const hints = await navigator.userAgentData?.getHighEntropyValues(["architecture"]);
    if (hints) return hints.architecture === "arm";
  } catch {}
  return /aarch64|arm64/i.test(navigator.userAgent);
}

// Point the hero button at the visitor's own build, highlight its card and pick the modifier key.
// Phones and tablets keep the generic button, which leads to every download, and pages without downloads skip this.
async function pointDownloadAtVisitor() {
  const os = detectOS();
  const hero = document.getElementById("hero-download");
  const card = os && document.getElementById(`dl-${os}`);
  if (!hero || !card) return;

  const names = { windows: "Windows", macos: "macOS", linux: "Linux" };
  const main = card.querySelector(".dl-main");
  const meta = document.getElementById("hero-download-meta");
  const icon = hero.querySelector("svg");
  hero.href = main.href;
  icon.setAttribute("class", "logo");
  icon.querySelector("use").setAttribute("href", `logos.svg#l-${os === "macos" ? "apple" : os}`);
  document.getElementById("hero-download-label").textContent = `Download for ${names[os]}`;
  meta.textContent = main.dataset.meta;
  card.classList.add("dl-detected");
  document.querySelector(`.cli-row[data-os="${os}"]`)?.classList.add("cli-detected");

  if (os === "macos") {
    for (const key of document.querySelectorAll("kbd[data-mod]")) {
      key.textContent = "⌘";
      key.title = "Command";
    }
  }

  const arm = os === "linux" && document.querySelector(".dl-arm");
  if (arm && (await onArm())) {
    hero.href = arm.href;
    meta.textContent = arm.dataset.meta;
  }
}

// The hero's screenshot swaps in the demo video on click, so none of it loads before. Each chapter under it starts it
// at the time the video's recording wrote down, and fills up as it plays.
function setUpDemo() {
  const button = document.getElementById("demo");
  if (!button) return;
  const chapters = [...document.querySelectorAll(".chapter[data-chapter]")];
  const startOf = (chapter) => Number(chapter.dataset.t) || 0;
  let video = null;

  // A chapter lasts until the next one starts.
  const showProgress = () => {
    const now = video.currentTime;
    chapters.forEach((chapter, index) => {
      const from = startOf(chapter);
      const to = index + 1 < chapters.length ? startOf(chapters[index + 1]) : video.duration;
      const playing = now >= from && now < to;
      chapter.style.setProperty("--played", playing ? (now - from) / (to - from) : Number(now >= to));
      if (playing) chapter.setAttribute("aria-current", "true");
      else chapter.removeAttribute("aria-current");
    });
  };

  const start = (at) => {
    if (!video) {
      video = document.createElement("video");
      video.className = "demo-video";
      video.src = button.dataset.video;
      video.poster = button.querySelector("img").currentSrc;
      video.width = 1920;
      video.height = 1080;
      video.controls = true;
      video.playsInline = true;
      video.setAttribute("aria-label", "BarSQL demo video");
      video.addEventListener("timeupdate", showProgress);
      video.addEventListener("seeking", showProgress);
      button.replaceWith(video);
    }
    const play = () => {
      video.currentTime = at;
      video.play().catch(() => {});
    };
    if (video.readyState >= HTMLMediaElement.HAVE_METADATA) play();
    else video.addEventListener("loadedmetadata", play, { once: true });
    video.focus();
  };

  button.addEventListener("click", () => start(0));
  for (const chapter of chapters) {
    chapter.addEventListener("click", () => start(startOf(chapter)));
  }
  fetch("demo-chapters.json")
    .then((response) => (response.ok ? response.json() : []))
    .then((times) => {
      for (const { id, t } of times) {
        const chapter = chapters.find((chapter) => chapter.dataset.chapter === id);
        if (!chapter) continue;
        chapter.dataset.t = t;
        chapter.querySelector(".chapter-time").textContent =
          `${Math.floor(t / 60)}:${String(Math.floor(t % 60)).padStart(2, "0")}`;
      }
    })
    .catch(() => {});
}

// Lightbox with every screenshot on the page, full size and in order. Arrow keys, swipes and the buttons move between them.
// The hero's screenshot too, though its click plays the demo.
function setUpLightbox() {
  const box = document.getElementById("lightbox");
  if (!box) return;
  const img = box.querySelector("img");
  const caption = box.querySelector(".lightbox-caption");
  const count = box.querySelector(".lightbox-count");
  const closeButton = box.querySelector(".lightbox-close");
  const prevButton = box.querySelector(".lightbox-prev");
  const nextButton = box.querySelector(".lightbox-next");
  const focusable = [closeButton, prevButton, nextButton];
  const shots = [...document.querySelectorAll("[data-shot]")];

  const seen = new Set();
  const items = shots
    .filter((shot) => !seen.has(shot.dataset.shot) && seen.add(shot.dataset.shot))
    .map((shot) => ({ id: shot.dataset.shot, caption: shot.dataset.caption, alt: shot.querySelector("img").alt }))
    .sort((a, b) => a.id - b.id);

  let index = 0;
  let opener = null;
  let touchX = null;

  const source = (item) => `screenshots/${item.id}.webp`;

  const show = (at) => {
    index = (at + items.length) % items.length;
    const item = items[index];
    img.src = source(item);
    img.alt = item.alt;
    caption.textContent = item.caption;
    count.textContent = `${index + 1} / ${items.length}`;
    new Image().src = source(items[(index + 1) % items.length]);
  };

  const open = (id, trigger) => {
    opener = trigger;
    show(Math.max(0, items.findIndex((item) => item.id === id)));
    box.hidden = false;
    document.body.style.overflow = "hidden";
    closeButton.focus();
  };

  const close = () => {
    box.hidden = true;
    document.body.style.overflow = "";
    opener?.focus();
  };

  for (const shot of document.querySelectorAll(".shot[data-shot]")) {
    shot.addEventListener("click", () => open(shot.dataset.shot, shot));
  }

  closeButton.addEventListener("click", close);
  prevButton.addEventListener("click", (event) => {
    event.stopPropagation();
    show(index - 1);
  });
  nextButton.addEventListener("click", (event) => {
    event.stopPropagation();
    show(index + 1);
  });
  img.addEventListener("click", (event) => event.stopPropagation());
  box.addEventListener("click", close);

  document.addEventListener("keydown", (event) => {
    if (box.hidden) return;
    if (event.key === "Escape") close();
    else if (event.key === "ArrowRight") show(index + 1);
    else if (event.key === "ArrowLeft") show(index - 1);
    else if (event.key === "Tab") {
      const at = focusable.indexOf(document.activeElement);
      focusable[(at + (event.shiftKey ? -1 : 1) + focusable.length) % focusable.length].focus();
      event.preventDefault();
    }
  });

  box.addEventListener("touchstart", (event) => {
    touchX = event.touches[0].clientX;
  }, { passive: true });
  box.addEventListener("touchend", (event) => {
    if (touchX === null) return;
    const dx = event.changedTouches[0].clientX - touchX;
    touchX = null;
    if (Math.abs(dx) > 50) show(index + (dx < 0 ? 1 : -1));
  });
}

// Without clipboard access, as on a plain http page, the command is selected to copy by hand.
function setUpCopyButtons() {
  const copyIcon = "icons.svg#i-copy";
  const copyLabel = "Copy the command";
  for (const cmd of document.querySelectorAll(".cli-cmd")) {
    cmd.insertAdjacentHTML(
      "beforeend",
      `<button class="nav-icon cli-copy" type="button" aria-label="${copyLabel}"><svg class="icon" aria-hidden="true"><use href="${copyIcon}"/></svg></button>`,
    );
    const button = cmd.lastElementChild;
    const icon = button.querySelector("use");
    const code = cmd.querySelector("code");
    let timer;
    button.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText(code.textContent);
      } catch {
        getSelection().selectAllChildren(code);
        return;
      }
      icon.setAttribute("href", "icons.svg#i-check");
      button.setAttribute("aria-label", "Copied");
      clearTimeout(timer);
      timer = setTimeout(() => {
        icon.setAttribute("href", copyIcon);
        button.setAttribute("aria-label", copyLabel);
      }, 1500);
    });
  }
}

setUpTheme();
pointDownloadAtVisitor();
setUpCopyButtons();
setUpDemo();
setUpLightbox();
