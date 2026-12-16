/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// NeoSymbian (browser WB10l): the controls over the picture (media-controls.css), in three sizes by the player's
// width; they hide 3 s into playing and a tap shows them. A double tap on the left or right third jumps 10 s; the
// time shows what is left when tapped; ⋮ sets the speed; the seek bar follows a finger.

(() => {
  "use strict";

  // States.
  const BUFFERING = "buffering";
  const ENDED = "ended";
  const ERRORED = "errored";
  const PAUSED = "paused";
  const PLAYING = "playing";

  // State transitions.
  const TRANSITIONS = {
    buffer: {
      paused: BUFFERING,
      playing: BUFFERING
    },
    end: {
      buffering: ENDED,
      playing: ENDED,
      paused: ENDED
    },
    error: {
      buffering: ERRORED,
      ended: ERRORED,
      playing: ERRORED,
      paused: ERRORED
    },
    pause: {
      buffering: PAUSED,
      playing: PAUSED,
      // https://html.spec.whatwg.org/multipage/#playing-the-media-resource
      // > It is possible for a media element to have both ended playback
      // > and paused for user interaction at the same time.
      ended: ENDED,
    },
    play: {
      buffering: PLAYING,
      ended: PLAYING,
      paused: PLAYING
    }
  };

  // The player's width (CSS px) where the layout changes.
  const WIDE = 420;
  const MEDIUM = 240;
  const MENU_H = 280; // the bar (56) + the speed list (212) + a margin
  const HIDE_MS = 3000;
  const DOUBLE_TAP_MS = 300;
  const JUMP_S = 10;
  const SPEEDS = [0.5, 1, 1.25, 1.5, 2];

  function generateMarkup(isAudioOnly) {
    const video = isAudioOnly ? "" : `
        <div class="ripple back">−${JUMP_S} s</div>
        <div class="ripple ahead">+${JUMP_S} s</div>
        <div id="spinner" class="spinner hidden"></div>
        <button id="big-play" class="big paused" aria-label="Play"></button>`;
    return `
      <div id="overlay" class="overlay">${video}
        <div id="bar" class="bar">
          <button id="play-pause-button" class="paused" aria-label="Play"></button>
          <span id="time" class="time">0:00 / 0:00</span>
          <div id="seek" class="seek">
            <div class="track"></div>
            <div id="buffered" class="buffered"></div>
            <div id="played" class="played"></div>
            <div id="knob" class="knob"></div>
          </div>
          <span class="spacer"></span>
          <button id="volume-switch" class="volumeup" aria-label="Mute"></button>
          <button id="speed-button" class="more" aria-label="Speed"></button>
          ${isAudioOnly ? "" : '<button id="fullscreen-switch" class="fullscreen" aria-label="Full screen"></button>'}
        </div>
        <div id="speed-menu" class="menu hidden">
          ${SPEEDS.map(s => `<div data-speed="${s}">${s == 1 ? "Normal" : s + "×"}</div>`).join("")}
        </div>
      </div>
    `;
  }

  function camelCase(str) {
    const rdashes = /-(.)/g;
    return str.replace(rdashes, (str, p1) => {
      return p1.toUpperCase();
    });
  }

  // Seconds as "h:mm:ss" or "m:ss".
  function formatTime(seconds) {
    const time = Math.max(0, Math.round(seconds));
    const hours = Math.floor(time / 3600);
    const mins = Math.floor((time % 3600) / 60);
    const secs = time % 60;
    const s = secs.toString().padStart(2, "0");
    return hours ? `${hours}:${mins.toString().padStart(2, "0")}:${s}` : `${mins}:${s}`;
  }

  class MediaControls {
    constructor() {
      this.nonce = Date.now();
      // Get the instance of the shadow root where these controls live.
      this.controls = document.servoGetMediaControls("@@@id@@@");
      // Get the instance of the host of these controls.
      this.media = this.controls.host;

      this.mutationObserver = new MutationObserver((mutations) => {
        for (const mutation of mutations) {
          // Here we handle the `controls` attribute removal.
          if (mutation.type === "attributes") {
            if (this.media.hasAttribute('controls')) {
              this.initializeDom();
            } else {
              this.cleanupDom();
            }
            return;
          }
          // Here we handle element removal from DOM.
          if (mutation.type === "childList") {
            for (const node of mutation.removedNodes) {
              if (node === this.media) {
                this.cleanupDom();
                this.cleanupCompleteControls();
                return;
              }
            }
          }
        }
      });
      this.mutationObserver.observe(this.media, {
        attributeFilter: ["controls"]
      });
      if (this.media.parentNode) {
        this.mutationObserver.observe(this.media.parentNode, {
          childList: true
        });
      }

      this.isAudioOnly = this.media.localName == "audio";

      // We also render the shadowtree for cues, which means that the
      // controls scripts run, but we don't want to show anything.
      // The above mutation observer then ensures that the controls do
      // render if at a later stage these controls should be shown.
      if (this.media.hasAttribute('controls')) {
        this.initializeDom();
      }
    }

    initializeDom() {
      // Do not reinitialize twice
      if (this.root) {
        return;
      }

      // Create root element and load markup.
      this.root = document.createElement("div");
      this.root.classList.add("controls-container");
      if (this.isAudioOnly) {
        this.root.classList.add("audio");
      }
      this.root.innerHTML = generateMarkup(this.isAudioOnly);
      this.controls.firstChild.appendChild(this.root);

      const elementNames = [
        "overlay",
        "bar",
        "play-pause-button",
        "time",
        "seek",
        "buffered",
        "played",
        "knob",
        "volume-switch",
        "speed-button",
        "speed-menu"
      ];
      if (!this.isAudioOnly) {
        elementNames.push("fullscreen-switch", "big-play", "spinner");
      }

      // Import elements.
      this.elements = {};
      elementNames.forEach(id => {
        this.elements[camelCase(id)] = this.controls.getElementById(id);
      });
      this.ripples = this.isAudioOnly ? [] : [
        this.root.querySelector(".ripple.back"),
        this.root.querySelector(".ripple.ahead")
      ];

      this.showLeft = false; // the time shows what is left
      this.dragging = null; // 0–1 while a finger is on the seek bar
      this.lastTap = null; // { at, side } of a tap waiting for a second one
      this.tapTimer = null;
      this.hideTimer = null;
      this.size = null;

      // Add event listeners.
      this.mediaEvents = [
        "play",
        "pause",
        "ended",
        "volumechange",
        "ratechange",
        "loadeddata",
        "loadstart",
        "timeupdate",
        "durationchange",
        "progress",
        "playing",
        "waiting",
        "canplay",
        "canplaythrough",
        "seeking",
        "seeked",
        "emptied",
        "loadedmetadata",
        "error",
        "suspend",
        "resize"
      ];
      this.mediaEvents.forEach(event => {
        this.media.addEventListener(event, this);
      });

      const e = this.elements;
      this.controlEvents = [
        { el: e.overlay, type: "click" },
        { el: e.bar, type: "click" },
        { el: e.playPauseButton, type: "click" },
        { el: e.time, type: "click" },
        { el: e.volumeSwitch, type: "click" },
        { el: e.speedButton, type: "click" },
        { el: e.speedMenu, type: "click" },
        { el: e.seek, type: "click" },
        { el: e.seek, type: "touchstart" },
        { el: e.seek, type: "touchmove" },
        { el: e.seek, type: "touchend" },
        { el: e.seek, type: "touchcancel" }
      ];
      if (!this.isAudioOnly) {
        this.controlEvents.push(
          { el: e.fullscreenSwitch, type: "click" },
          { el: e.bigPlay, type: "click" }
        );
      }
      this.controlEvents.forEach(({ el, type }) => {
        el.addEventListener(type, this);
      });
      this.onResize = () => this.render();
      window.addEventListener("resize", this.onResize);
      document.addEventListener("fullscreenchange", this.onResize);

      // Create state transitions.
      //
      // It exposes one method per transition. i.e. this.pause(), this.play(), etc.
      // For each transition, we check that the transition is possible and call
      // the `onStateChange` handler.
      for (let name in TRANSITIONS) {
        if (!TRANSITIONS.hasOwnProperty(name)) {
          continue;
        }
        this[name] = () => {
          const from = this.state;
          const to = TRANSITIONS[name][from];
          // NeoSymbian: a transition that doesn't apply leaves the state as it is (media events come in any order)
          if (!to || from == to) {
            return;
          }

          // Transition to the next state.
          this.state = to;
          this.onStateChange(from);
        };
      }

      // Set initial state.
      this.state = this.media.paused ? PAUSED : PLAYING;
      this.onStateChange(null);
    }

    cleanupDom() {
      if (!this.root) {
        return;
      }
      this.mediaEvents.forEach(event => {
        this.media.removeEventListener(event, this);
      });
      this.controlEvents.forEach(({ el, type }) => {
        el.removeEventListener(type, this);
      });
      window.removeEventListener("resize", this.onResize);
      document.removeEventListener("fullscreenchange", this.onResize);
      clearTimeout(this.hideTimer);
      clearTimeout(this.tapTimer);
      this.root.remove();
      this.root = null;
    }

    cleanupCompleteControls() {
      this.mutationObserver.disconnect();
      this.mutationObserver = null;
      this.media = null;
      this.controls = null;
    }

    // State change handler
    onStateChange(from) {
      if (this.state == PLAYING) {
        this.poke();
      } else {
        this.show(false);
      }
      this.render(from);
    }

    // The controls shown; while playing they hide again HIDE_MS after the last touch.
    poke() {
      this.show(this.state == PLAYING);
    }

    show(thenHide) {
      clearTimeout(this.hideTimer);
      this.elements.overlay.classList.remove("idle");
      if (thenHide && !this.isAudioOnly) {
        this.hideTimer = setTimeout(() => {
          if (this.state == PLAYING && this.dragging === null && this.elements.speedMenu.classList.contains("hidden")) {
            this.elements.overlay.classList.add("idle");
          }
        }, HIDE_MS);
      }
    }

    hide() {
      clearTimeout(this.hideTimer);
      this.elements.overlay.classList.add("idle");
    }

    render(from = this.state) {
      if (!this.root) {
        return;
      }
      const e = this.elements;

      // The layout for the player's width.
      const box = this.media.getBoundingClientRect();
      const width = box.width;
      // an audio player is one row: no picture to stack over
      const size = this.isAudioOnly || width >= WIDE ? "wide" : width >= MEDIUM ? "medium" : "small";
      // the speed list stands above the buttons; a short player gets it as one row along the top
      e.speedMenu.classList.toggle("row", !this.isAudioOnly && box.height < MENU_H);
      if (size != this.size) {
        if (this.size) {
          this.root.classList.remove(this.size);
        }
        this.root.classList.add(size);
        this.size = size;
      }

      // Play/pause, here and in the middle.
      const icon = this.state == ERRORED ? PAUSED : this.state;
      for (const button of [e.playPauseButton, e.bigPlay]) {
        if (!button) {
          continue;
        }
        button.className = button === e.bigPlay ? `big ${icon == BUFFERING ? PAUSED : icon}` : icon;
        button.setAttribute("aria-label", this.state == PLAYING ? "Pause" : "Play");
      }
      if (e.bigPlay) {
        // the middle one while it waits for the user (small players have no other: there it pauses too, shown by a
        // tap); buffering shows the spinner there instead
        e.bigPlay.classList.toggle(
          "hidden",
          this.state == BUFFERING || (this.state == PLAYING && this.size != "small")
        );
        e.spinner.classList.toggle("hidden", this.state != BUFFERING);
      }

      // The seek bar and the time.
      const duration = this.media.duration;
      const time = this.media.currentTime || 0;
      const known = Number.isFinite(duration) && duration > 0;
      this.root.classList.toggle("live", !known);
      const at = this.dragging !== null ? this.dragging : known ? time / duration : 0;
      const pct = `${Math.min(100, Math.max(0, at * 100))}%`;
      e.played.style.width = pct;
      e.knob.style.left = pct;
      e.buffered.style.width = `${known ? Math.min(100, (this.bufferedEnd(time) / duration) * 100) : 0}%`;
      const shown = this.dragging !== null && known ? this.dragging * duration : time;
      e.time.textContent = !known
        ? formatTime(shown)
        : this.showLeft
          ? `−${formatTime(duration - shown)}`
          : `${formatTime(shown)} / ${formatTime(duration)}`;

      // Volume.
      const muted = this.media.muted || !this.media.volume;
      e.volumeSwitch.className = muted ? "muted" : "volumeup";
      e.volumeSwitch.setAttribute("aria-label", muted ? "Sound on" : "Mute");

      // Speed.
      for (const item of e.speedMenu.children) {
        item.classList.toggle("on", parseFloat(item.dataset.speed) == this.media.playbackRate);
      }

      if (e.fullscreenSwitch) {
        const full = document.fullscreenElement === this.media;
        e.fullscreenSwitch.className = full ? "exit-fullscreen" : "fullscreen";
      }
    }

    // The end of the downloaded range the position is in (seconds).
    bufferedEnd(time) {
      const b = this.media.buffered;
      let end = 0;
      for (let i = 0; i < b.length; i++) {
        if (b.start(i) <= time + 0.5) {
          end = Math.max(end, b.end(i));
        }
      }
      return end;
    }

    handleEvent(event) {
      if (!event.isTrusted) {
        console.warn(`Drop untrusted event ${event.type}`);
        return;
      }

      if (this.mediaEvents.includes(event.type)) {
        this.onMediaEvent(event);
      } else {
        this.onControlEvent(event);
      }
    }

    onControlEvent(event) {
      const e = this.elements;
      const target = event.currentTarget;
      if (event.type.startsWith("touch")) {
        this.onSeekTouch(event);
        return;
      }
      // a tap on a control stays there: the picture under it doesn't see it
      if (target !== e.overlay) {
        event.stopPropagation();
      }
      if (target !== e.speedMenu && target !== e.speedButton) {
        e.speedMenu.classList.add("hidden");
      }
      switch (target) {
        case e.overlay:
          this.onPictureTap(event);
          return;
        case e.bigPlay:
        case e.playPauseButton:
          this.playOrPause();
          break;
        case e.time:
          this.showLeft = !this.showLeft;
          this.render();
          break;
        case e.volumeSwitch:
          this.toggleMuted();
          break;
        case e.fullscreenSwitch:
          this.toggleFullscreen();
          break;
        case e.speedButton:
          e.speedMenu.classList.toggle("hidden");
          this.render();
          break;
        case e.speedMenu: {
          const speed = parseFloat(event.target.dataset && event.target.dataset.speed);
          if (Number.isFinite(speed)) {
            this.media.playbackRate = speed;
          }
          e.speedMenu.classList.add("hidden");
          break;
        }
        case e.seek:
          this.seekTo(this.fraction(event.clientX));
          break;
      }
      this.poke();
    }

    // One tap shows or hides the controls; two quick taps on the left or right third jump back or ahead.
    onPictureTap(event) {
      const e = this.elements;
      if (!e.speedMenu.classList.contains("hidden")) {
        e.speedMenu.classList.add("hidden");
        this.poke();
        return;
      }
      // Servo's first tap on a page can hit the overlay instead of the button inside it (Pixel, 2026-12-16)
      const big = e.bigPlay && !e.bigPlay.classList.contains("hidden") && e.bigPlay.getBoundingClientRect();
      if (big && event.clientX >= big.left && event.clientX <= big.right &&
          event.clientY >= big.top && event.clientY <= big.bottom) {
        this.playOrPause();
        this.poke();
        return;
      }
      const box = this.media.getBoundingClientRect();
      const x = (event.clientX - box.left) / box.width;
      const side = x < 1 / 3 ? -1 : x > 2 / 3 ? 1 : 0;
      const now = Date.now();
      if (this.lastTap && side != 0 && this.lastTap.side == side && now - this.lastTap.at < DOUBLE_TAP_MS) {
        clearTimeout(this.tapTimer);
        this.lastTap = { at: now, side }; // a third tap jumps again
        this.jump(side);
        return;
      }
      this.lastTap = { at: now, side };
      clearTimeout(this.tapTimer);
      // the side thirds wait to see if a second tap comes; the middle acts at once
      const act = () => {
        this.lastTap = null;
        if (this.isAudioOnly) {
          return;
        }
        if (this.state == PLAYING && !e.overlay.classList.contains("idle")) {
          this.hide();
        } else {
          this.poke();
        }
      };
      if (side == 0 || this.isAudioOnly) {
        act();
      } else {
        this.tapTimer = setTimeout(act, DOUBLE_TAP_MS);
      }
    }

    jump(side) {
      const duration = this.media.duration;
      let t = this.media.currentTime + side * JUMP_S;
      if (Number.isFinite(duration)) {
        t = Math.min(t, duration);
      }
      this.media.currentTime = Math.max(0, t);
      const ripple = this.ripples[side < 0 ? 0 : 1];
      ripple.classList.add("on");
      clearTimeout(ripple.timer);
      ripple.timer = setTimeout(() => ripple.classList.remove("on"), 600);
    }

    // 0–1 along the seek bar for a clientX.
    fraction(clientX) {
      const r = this.elements.seek.getBoundingClientRect();
      return r.width > 0 ? Math.min(1, Math.max(0, (clientX - r.left) / r.width)) : 0;
    }

    seekTo(fraction) {
      const duration = this.media.duration;
      if (Number.isFinite(duration) && duration > 0) {
        this.media.currentTime = fraction * duration;
      }
    }

    // A finger on the seek bar: the knob and the time follow it, the video goes there when it lifts.
    onSeekTouch(event) {
      const touch = event.changedTouches && event.changedTouches[0];
      event.stopPropagation();
      switch (event.type) {
        case "touchstart":
        case "touchmove":
          if (touch) {
            this.dragging = this.fraction(touch.clientX);
          }
          event.preventDefault(); // no click after it, and the page doesn't scroll
          this.show(false);
          break;
        case "touchend":
          if (this.dragging !== null) {
            this.seekTo(touch ? this.fraction(touch.clientX) : this.dragging);
          }
          this.dragging = null;
          this.poke();
          break;
        case "touchcancel":
          this.dragging = null;
          this.poke();
          break;
      }
      this.render();
    }

    // HTMLMediaElement event handler
    onMediaEvent(event) {
      switch (event.type) {
        case "ended":
          this.end();
          break;
        case "play":
        case "pause":
          // Transition to PLAYING or PAUSED state.
          this[event.type]();
          break;
        case "waiting":
          this.buffer();
          break;
        case "playing":
          if (this.state == BUFFERING) {
            this.play();
          }
          break;
        case "error":
          this.error();
          break;
        default:
          this.render();
          break;
      }
    }

    /* Media actions */

    playOrPause() {
      switch (this.state) {
        case PLAYING:
          this.media.pause();
          break;
        case BUFFERING:
          if (this.media.paused) {
            this.media.play();
          } else {
            this.media.pause();
          }
          break;
        case ENDED:
        case PAUSED:
          this.media.play();
          break;
      }
    }

    toggleMuted() {
      this.media.muted = !this.media.muted;
    }

    toggleFullscreen() {
      const { fullscreenEnabled, fullscreenElement } = document;
      if (fullscreenEnabled && fullscreenElement === this.media) {
        document.exitFullscreen().then(() => this.render());
      } else {
        this.media.requestFullscreen().then(() => this.render());
      }
    }
  }

  new MediaControls();
})();
