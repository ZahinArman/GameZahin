(() => {
  "use strict";

  const invoke = window.__TAURI__.core.invoke;
  const listen = window.__TAURI__.event.listen;

  const SOURCES = ["All", "Steam", "Epic", "GOG", "Found"];
  const MAX_COVER_CONCURRENCY = 4;
  const LAUNCH_FEEDBACK_MS = 2000;
  const TOAST_DURATION_MS = 4000;
  const NEW_GAME_CHECK_INTERVAL_MS = 5 * 60 * 1000;
  const NEW_GAME_FOCUS_THROTTLE_MS = 30 * 1000;

  // Same-hue tonal gradients for missing cover sleeves
  const GRADIENTS = [
    "linear-gradient(160deg, #4a4263, #29243a)",
    "linear-gradient(160deg, #325949, #1c362c)",
    "linear-gradient(160deg, #724e32, #442d1c)",
    "linear-gradient(160deg, #3a4f66, #223040)",
    "linear-gradient(160deg, #7a3438, #481d20)",
    "linear-gradient(160deg, #2b5c66, #193840)",
    "linear-gradient(160deg, #5d3e6e, #352142)",
    "linear-gradient(160deg, #6e453b, #412721)",
    "linear-gradient(160deg, #45593c, #283622)",
    "linear-gradient(160deg, #3d486b, #232a42)",
    "linear-gradient(160deg, #6b3b54, #3d1f30)",
    "linear-gradient(160deg, #4b4a54, #2a2930)",
  ];

  // State
  let allGames = [];
  let activeSource = "All";
  let searchQuery = "";
  let isScanning = false;
  let lastFocusedCard = null;
  let currentModalGame = null;
  let modalPlayTimer = null;
  let toastTimer = null;
  let isCheckingNew = false;
  let scanCount = 0;
  let lastNewGameCheck = 0;

  // Cover cache in renderer: game.id -> string | null (resolved)
  const coverCache = new Map();
  const coverQueue = [];
  const queuedIds = new Set();
  let coversInFlight = 0;

  // Built with the cards: game.id -> card element / game
  const cardById = new Map();
  const gameById = new Map();

  // DOM elements
  const subtitleEl = document.getElementById("subtitle");
  const progressEl = document.getElementById("scan-progress");
  const progressTextEl = document.getElementById("scan-progress-text");
  const rescanBtn = document.getElementById("rescan-btn");
  const searchWrap = document.querySelector(".search-wrap");
  const searchInput = document.getElementById("search-input");
  const filterChipsEl = document.getElementById("filter-chips");
  const gridEl = document.getElementById("games-grid");
  const emptyStateEl = document.getElementById("empty-state");
  const emptyTitleEl = document.getElementById("empty-title");
  const emptyDescEl = document.getElementById("empty-desc");

  const modalBackdrop = document.getElementById("modal-backdrop");
  const modalTitle = document.getElementById("modal-title");
  const modalSource = document.getElementById("modal-source");
  const modalRoot = document.getElementById("modal-root");
  const modalExe = document.getElementById("modal-exe");
  const modalClose = document.getElementById("modal-close");
  const modalPlayBtn = document.getElementById("modal-play");
  const modalPlayLabel = document.getElementById("modal-play-label");
  const toastEl = document.getElementById("toast");

  // Lazy cover observer
  const coverObserver = new IntersectionObserver(
    (entries) => {
      for (const entry of entries) {
        if (!entry.isIntersecting) continue;
        const card = entry.target;
        coverObserver.unobserve(card);
        const gameId = card.dataset.gameId;
        const game = gameById.get(gameId);
        if (game) {
          enqueueCoverLoad(game, card);
        }
      }
    },
    { root: document.querySelector(".grid-container"), rootMargin: "160px" }
  );

  function hashString(str) {
    let h = 2166136261;
    for (let i = 0; i < str.length; i++) {
      h ^= str.charCodeAt(i);
      h = Math.imul(h, 16777619);
    }
    return h >>> 0;
  }

  function gradientForName(name) {
    return GRADIENTS[hashString(name) % GRADIENTS.length];
  }

  function countDrives(games) {
    const drives = new Set();
    for (const g of games) {
      if (g.root && g.root.length >= 2 && g.root[1] === ":") {
        drives.add(g.root[0].toUpperCase());
      }
    }
    return drives.size;
  }

  function updateSubtitle() {
    const count = allGames.length;
    if (count === 0) {
      subtitleEl.textContent = isScanning ? "Scanning drives…" : "No games scanned yet";
      return;
    }
    const drives = countDrives(allGames);
    const gameWord = count === 1 ? "game" : "games";
    const driveWord = drives === 1 ? "drive" : "drives";
    subtitleEl.textContent =
      drives > 0 ? `${count} ${gameWord} on ${drives} ${driveWord}` : `${count} ${gameWord}`;
  }

  function renderFilterChips() {
    const counts = { All: allGames.length, Steam: 0, Epic: 0, GOG: 0, Found: 0 };
    for (const g of allGames) {
      if (Object.prototype.hasOwnProperty.call(counts, g.source)) {
        counts[g.source]++;
      }
    }

    filterChipsEl.innerHTML = "";
    for (const source of SOURCES) {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "chip" + (activeSource === source ? " active" : "");
      btn.setAttribute("role", "tab");
      btn.setAttribute("aria-selected", String(activeSource === source));

      const label = document.createElement("span");
      label.textContent = source;

      const countSpan = document.createElement("span");
      countSpan.className = "chip-count";
      countSpan.textContent = String(counts[source]);

      btn.append(label, countSpan);
      btn.addEventListener("click", () => {
        if (activeSource === source) return;
        activeSource = source;
        renderFilterChips();
        applyFilter();
      });
      filterChipsEl.appendChild(btn);
    }
  }

  function applyCoverUrl(card, url) {
    if (!url || !card.isConnected) return;
    const img = card.querySelector(".card-cover");
    if (!img) return;
    img.onload = () => {
      img.classList.add("loaded");
    };
    img.onerror = () => {
      img.removeAttribute("src");
      img.classList.remove("loaded");
    };
    img.src = url;
  }

  function enqueueCoverLoad(game, card) {
    if (coverCache.has(game.id)) {
      applyCoverUrl(card, coverCache.get(game.id));
      return;
    }
    if (queuedIds.has(game.id)) return;
    queuedIds.add(game.id);
    coverQueue.push({ game, card });
    pumpCoverQueue();
  }

  function pumpCoverQueue() {
    while (coversInFlight < MAX_COVER_CONCURRENCY && coverQueue.length > 0) {
      const item = coverQueue.shift();
      coversInFlight++;
      invoke("get_cover", {
        name: item.game.name,
        steamAppid: item.game.steam_appid ?? null,
      })
        .then((url) => {
          const resolved = url || null;
          coverCache.set(item.game.id, resolved);
          applyCoverUrl(item.card, resolved);
        })
        .catch(() => {
          coverCache.set(item.game.id, null);
        })
        .finally(() => {
          queuedIds.delete(item.game.id);
          coversInFlight--;
          pumpCoverQueue();
        });
    }
  }

  function isLaunchable(game) {
    return Boolean(
      game &&
        (game.steam_appid != null ||
          (typeof game.exe === "string" && game.exe.trim() !== ""))
    );
  }

  function showToast(message, kind = "error") {
    if (toastTimer) clearTimeout(toastTimer);
    toastEl.classList.toggle("info", kind === "info");
    toastEl.textContent = String(message || "Failed to launch game");
    toastEl.classList.add("visible");
    toastTimer = setTimeout(() => {
      toastEl.classList.remove("visible");
      toastTimer = null;
    }, TOAST_DURATION_MS);
  }

  function createPlayIconSvg() {
    const ns = "http://www.w3.org/2000/svg";
    const svg = document.createElementNS(ns, "svg");
    svg.setAttribute("class", "icon play-icon");
    svg.setAttribute("width", "14");
    svg.setAttribute("height", "14");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("fill", "currentColor");
    svg.setAttribute("aria-hidden", "true");
    const poly = document.createElementNS(ns, "polygon");
    poly.setAttribute("points", "7 4.5 20 12 7 19.5");
    svg.appendChild(poly);
    return svg;
  }

  function resetModalPlayButton() {
    if (modalPlayTimer) {
      clearTimeout(modalPlayTimer);
      modalPlayTimer = null;
    }
    modalPlayBtn.disabled = false;
    modalPlayLabel.textContent = "Play";
  }

  async function launchGame(game, trigger) {
    if (!isLaunchable(game)) return;

    let reset = null;
    if (trigger.kind === "modal") {
      if (modalPlayBtn.disabled) return;
      modalPlayBtn.disabled = true;
      modalPlayLabel.textContent = "Starting…";
      modalPlayTimer = setTimeout(resetModalPlayButton, LAUNCH_FEEDBACK_MS);
      reset = resetModalPlayButton;
    } else if (trigger.kind === "card") {
      const { card, playBtn } = trigger;
      if (playBtn.disabled) return;
      card.classList.add("launching");
      playBtn.classList.add("launching");
      playBtn.disabled = true;
      playBtn.textContent = "Starting…";
      let timer = null;
      reset = () => {
        if (timer) {
          clearTimeout(timer);
          timer = null;
        }
        if (!playBtn.isConnected) return;
        card.classList.remove("launching");
        playBtn.classList.remove("launching");
        playBtn.disabled = false;
        playBtn.textContent = "";
        playBtn.appendChild(createPlayIconSvg());
      };
      timer = setTimeout(reset, LAUNCH_FEEDBACK_MS);
    }

    try {
      await invoke("launch_game", { id: game.id });
    } catch (err) {
      if (reset) reset();
      showToast(typeof err === "string" ? err : err?.message || String(err));
    }
  }

  function createGameCard(game) {
    const card = document.createElement("div");
    card.setAttribute("role", "button");
    card.tabIndex = 0;
    card.className = "game-card";
    card.dataset.gameId = game.id;
    card.setAttribute("aria-label", `${game.name} (${game.source})`);

    const placeholder = document.createElement("div");
    placeholder.className = "card-placeholder";
    placeholder.style.background = gradientForName(game.name);

    const placeholderTitle = document.createElement("span");
    placeholderTitle.className = "card-placeholder-title";
    placeholderTitle.textContent = game.name;
    placeholder.appendChild(placeholderTitle);

    const img = document.createElement("img");
    img.className = "card-cover";
    img.alt = "";
    img.decoding = "async";

    const overlay = document.createElement("div");
    overlay.className = "card-overlay";

    const nameEl = document.createElement("div");
    nameEl.className = "card-name";
    nameEl.textContent = game.name;

    const footer = document.createElement("div");
    footer.className = "card-overlay-footer";

    const badge = document.createElement("span");
    badge.className = "source-tag";
    badge.dataset.source = game.source;
    badge.textContent = game.source;
    footer.appendChild(badge);

    const launchable = isLaunchable(game);
    let playBtn = null;
    if (launchable) {
      playBtn = document.createElement("button");
      playBtn.type = "button";
      playBtn.className = "card-play-btn";
      playBtn.setAttribute("aria-label", `Play ${game.name}`);
      playBtn.title = `Play ${game.name}`;
      playBtn.appendChild(createPlayIconSvg());
      footer.appendChild(playBtn);
    }

    overlay.append(nameEl, footer);
    card.append(placeholder, img, overlay);

    if (launchable) {
      let clickTimer = null;
      card.addEventListener("click", () => {
        if (clickTimer) return;
        clickTimer = setTimeout(() => {
          clickTimer = null;
          openModal(game, card);
        }, 220);
      });
      card.addEventListener("dblclick", () => {
        if (clickTimer) {
          clearTimeout(clickTimer);
          clickTimer = null;
        }
        launchGame(game, { kind: "card", card, playBtn });
      });
      playBtn.addEventListener("click", (e) => {
        e.stopPropagation();
        if (clickTimer) {
          clearTimeout(clickTimer);
          clickTimer = null;
        }
        launchGame(game, { kind: "card", card, playBtn });
      });
      playBtn.addEventListener("dblclick", (e) => e.stopPropagation());
    } else {
      card.addEventListener("click", () => openModal(game, card));
    }

    card.addEventListener("keydown", (e) => {
      if (e.target === card && (e.key === "Enter" || e.key === " ")) {
        e.preventDefault();
        openModal(game, card);
      }
    });

    // Cached covers too go through the observer: the card isn't in the page yet, and this keeps them lazy.
    coverObserver.observe(card);

    return card;
  }

  // Rebuild every card: only when the library itself changes.
  function renderGrid() {
    coverObserver.disconnect();
    coverQueue.length = 0;
    queuedIds.clear();
    gridEl.innerHTML = "";
    cardById.clear();
    gameById.clear();

    const frag = document.createDocumentFragment();
    for (const game of allGames) {
      const card = createGameCard(game);
      cardById.set(game.id, card);
      gameById.set(game.id, game);
      frag.appendChild(card);
    }
    gridEl.appendChild(frag);
    applyFilter();
  }

  // Search/source filter: just show or hide the existing cards.
  function applyFilter() {
    const q = searchQuery.trim().toLowerCase();
    let visible = 0;
    for (const game of allGames) {
      const card = cardById.get(game.id);
      if (!card) continue;
      const show =
        (activeSource === "All" || game.source === activeSource) &&
        (!q || game.name.toLowerCase().includes(q));
      card.hidden = !show;
      if (show) visible++;
    }

    if (visible === 0) {
      emptyStateEl.classList.remove("hidden");
      if (isScanning) {
        emptyTitleEl.textContent = "Scanning drives…";
        emptyDescEl.textContent = "Games appear here when the scan finishes";
      } else if (allGames.length === 0) {
        emptyTitleEl.textContent = "No games found";
        emptyDescEl.textContent = "Use the refresh button to scan your drives";
      } else {
        emptyTitleEl.textContent = "No matching games";
        emptyDescEl.textContent = "Clear the search or switch source";
      }
      return;
    }

    emptyStateEl.classList.add("hidden");
  }

  // Modal
  function openModal(game, triggerEl) {
    lastFocusedCard = triggerEl || document.activeElement;
    currentModalGame = game;
    resetModalPlayButton();
    modalTitle.textContent = game.name;
    modalSource.textContent = game.source;
    modalSource.dataset.source = game.source;
    modalRoot.textContent = game.root;
    modalExe.textContent = game.exe || "Not detected";
    modalPlayBtn.classList.toggle("hidden", !isLaunchable(game));
    modalBackdrop.classList.remove("hidden");
    (isLaunchable(game) ? modalPlayBtn : modalClose).focus();
  }

  function closeModal() {
    resetModalPlayButton();
    currentModalGame = null;
    modalBackdrop.classList.add("hidden");
    if (lastFocusedCard && lastFocusedCard.isConnected) {
      lastFocusedCard.focus();
    }
    lastFocusedCard = null;
  }

  modalPlayBtn.addEventListener("click", () => {
    if (currentModalGame) {
      launchGame(currentModalGame, { kind: "modal" });
    }
  });

  modalClose.addEventListener("click", closeModal);
  modalBackdrop.addEventListener("click", (e) => {
    if (e.target === modalBackdrop) closeModal();
  });

  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") {
      if (!modalBackdrop.classList.contains("hidden")) {
        closeModal();
      } else if (document.activeElement === searchInput) {
        searchInput.blur();
      }
      return;
    }
    if (
      e.key === "/" &&
      modalBackdrop.classList.contains("hidden") &&
      document.activeElement !== searchInput &&
      !e.ctrlKey &&
      !e.metaKey &&
      !e.altKey
    ) {
      e.preventDefault();
      searchInput.focus();
    }
  });

  // Scanning
  function truncatePath(p, maxLen = 46) {
    if (!p || p.length <= maxLen) return p || "";
    return p.slice(0, maxLen - 1) + "…";
  }

  async function runScan() {
    if (isScanning) return;
    isScanning = true;
    scanCount++;
    rescanBtn.disabled = true;
    rescanBtn.classList.add("scanning");
    progressTextEl.textContent = "Scanning… 0 folders · 0 games found";
    progressEl.classList.remove("hidden");
    updateSubtitle();
    if (allGames.length === 0) {
      applyFilter();
    }

    try {
      const games = await invoke("scan_library");
      allGames = Array.isArray(games) ? games : [];
    } catch (err) {
      console.error("Scan failed:", err);
    } finally {
      isScanning = false;
      rescanBtn.disabled = false;
      rescanBtn.classList.remove("scanning");
      progressEl.classList.add("hidden");
      updateSubtitle();
      renderFilterChips();
      renderGrid();
    }
  }

  rescanBtn.addEventListener("click", runScan);

  // New installs: a cheap check of the launchers and known game folders, not a full drive walk.
  async function checkNewGames() {
    if (isScanning || isCheckingNew) return;
    isCheckingNew = true;
    lastNewGameCheck = Date.now();
    const scansBefore = scanCount;
    try {
      const added = await invoke("check_new_games");
      // A scan that started meanwhile has the full picture; don't mix in an older answer.
      if (scanCount !== scansBefore || !Array.isArray(added) || added.length === 0) return;
      const ids = new Set(allGames.map((g) => g.id));
      const fresh = added.filter((g) => !ids.has(g.id));
      if (fresh.length === 0) return;
      allGames = allGames
        .concat(fresh)
        .sort((a, b) => a.name.toLowerCase().localeCompare(b.name.toLowerCase()));
      updateSubtitle();
      renderFilterChips();
      renderGrid();
      showToast(
        fresh.length === 1
          ? `New game added: ${fresh[0].name}`
          : `${fresh.length} new games added`,
        "info"
      );
    } catch (err) {
      console.error("New game check failed:", err);
    } finally {
      isCheckingNew = false;
    }
  }


  searchInput.addEventListener("input", () => {
    searchQuery = searchInput.value;
    searchWrap.classList.toggle("has-value", searchQuery.length > 0);
    applyFilter();
  });

  // Init
  async function init() {
    await listen("scan-progress", (event) => {
      if (!isScanning) return;
      const { dirs = 0, found = 0, current = "" } = event.payload || {};
      const dirText = Number(dirs).toLocaleString();
      const foundWord = found === 1 ? "game" : "games";
      const pathPart = current ? ` · ${truncatePath(current)}` : "";
      progressTextEl.textContent = `Scanning… ${dirText} folders · ${found} ${foundWord} found${pathPart}`;
    });

    try {
      const cached = await invoke("load_library");
      allGames = Array.isArray(cached) ? cached : [];
    } catch (err) {
      console.error("Failed to load cached library:", err);
      allGames = [];
    }

    updateSubtitle();
    renderFilterChips();
    renderGrid();

    // Only start checking once the library is loaded, so a check can't race the first load.
    const checkIfStale = () => {
      if (Date.now() - lastNewGameCheck >= NEW_GAME_FOCUS_THROTTLE_MS) checkNewGames();
    };
    // Nothing runs while the window is hidden/minimized.
    let checkTimer = null;
    const startTimer = () => {
      if (!checkTimer) checkTimer = setInterval(checkNewGames, NEW_GAME_CHECK_INTERVAL_MS);
    };
    const stopTimer = () => {
      clearInterval(checkTimer);
      checkTimer = null;
    };
    window.addEventListener("focus", () => {
      if (!document.hidden) checkIfStale();
    });
    document.addEventListener("visibilitychange", () => {
      if (document.hidden) {
        stopTimer();
      } else {
        startTimer();
        checkIfStale();
      }
    });
    if (!document.hidden) startTimer();

    if (allGames.length === 0) {
      await runScan();
    } else {
      checkNewGames();
    }
  }

  init();
})();
