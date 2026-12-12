// Plays the cameras of the open recordings side by side on one clock.
//
// The program hands over each camera's frames exactly as recorded (compressed H.264) and
// the web view decodes them, with the machine's hardware decoder where it has one. Only
// the frames around the moment being shown are ever fetched.

const Viewer = (() => {
  const { invoke } = window.__TAURI__.core;

  const AHEAD_MS = 600;     // how far ahead of the clock frames are decoded
  const BATCH = 12;         // frames fetched per request
  const SPEEDS = [0.5, 1, 2, 4];
  // Flags in a camera's frame index.
  const KEY = 1;       // a keyframe: decoding can start here
  const LEADING = 2;   // needs pictures from before the keyframe it follows

  let tiles = [];
  let startMs = 0;          // first and last moment of the recordings
  let endMs = 0;
  let nowMs = 0;            // the moment being shown
  let playing = false;
  let speed = 1;
  let anchor = null;        // { wall, time } the clock runs from while playing
  let solo = null;          // index of the enlarged camera, if any
  let active = false;       // the View tab is showing
  // What the web view is asked for under each choice in Settings.
  const ACCELERATION = { automatic: 'no-preference', hardware: 'prefer-hardware', software: 'prefer-software' };
  let decoding = 'automatic';
  let onChange = () => {};
  let onSave = () => {};      // a camera's own Save Picture button was pressed
  let rafId = 0;

  // Frame times are sent to the decoder as whole microseconds from the start.
  const stamp = ms => Math.round((ms - startMs) * 1000);

  const supported = async config => {
    try {
      return (await VideoDecoder.isConfigSupported(config)).supported;
    } catch {
      return false;
    }
  };

  // How to start a decoder for a stream under the choice in Settings. When the web view
  // refuses that choice the camera plays with automatic decoding instead, and says so
  // (`fellBack`); `config` is null only when it cannot be played at all.
  async function decoderConfig(codec) {
    const automatic = { codec, optimizeForLatency: true, hardwareAcceleration: ACCELERATION.automatic };
    const wanted = { ...automatic, hardwareAcceleration: ACCELERATION[decoding] };
    if (await supported(wanted)) return { config: wanted, fellBack: false };
    if (decoding !== 'automatic' && await supported(automatic)) return { config: automatic, fellBack: true };
    return { config: null, fellBack: false };
  }

  // A decoder given this many frames since it started without putting out one picture is
  // taken as not working: the choice in Settings is dropped for automatic decoding, and if
  // that does the same the camera is not played.
  const STALL_FRAMES = 48;

  // A camera is judged over this long a stretch of playing: whether it shows the pictures
  // it has for it, or falls behind.
  const JUDGE_MS = 3000;

  // What goes into the program's log (see `page_error` in the program).
  const log = message => { invoke('page_error', { message: `viewer: ${message}` }).catch(() => {}); };

  class Tile {
    constructor(index, info, host) {
      this.index = index;
      this.info = info;
      this.times = new Float64Array(0);   // where each frame sits, never running backwards
      this.stamps = new Float64Array(0);  // when each frame is shown
      this.keys = new Uint8Array(0);
      this.next = 0;            // next frame to hand to the decoder
      this.queue = [];          // decoded pictures waiting for their moment
      this.current = null;      // the picture on screen, kept for redrawing and saving
      this.generation = 0;      // bumped on every jump, so late results are dropped
      this.fetching = false;
      this.problem = null;
      this.refused = false;     // the web view cannot play this camera at all
      this.fellBack = false;    // plays with automatic decoding, the choice in Settings refused
      this.behind = false;      // shows fewer pictures than the camera recorded
      this.watch = null;        // { wall, at, shown } where the stretch being judged began
      this.shown = 0;           // pictures put on screen, for checking playback

      this.box = document.createElement('div');
      this.box.className = 'tile';
      this.canvas = document.createElement('canvas');
      this.name = document.createElement('div');
      this.name.className = 'tile-name';
      this.name.textContent = info.label;
      this.note = document.createElement('div');
      this.note.className = 'tile-note';
      this.save = document.createElement('button');
      this.save.className = 'tile-save';
      this.save.textContent = 'Save Picture';
      this.save.title = 'Save what this camera is showing as a picture';
      this.save.disabled = true;   // until the camera shows a picture
      this.save.onclick = event => {
        // The click must not also enlarge or shrink the camera.
        event.stopPropagation();
        onSave(index);
      };
      this.warning = document.createElement('div');
      this.warning.className = 'tile-warning';
      this.warning.hidden = true;
      this.box.append(this.canvas, this.name, this.note, this.warning, this.save);
      this.box.onclick = () => setSolo(solo === index ? null : index);
      host.append(this.box);
      new ResizeObserver(() => this.fit()).observe(this.box);
    }

    async load() {
      const raw = await invoke('camera_index', { camera: this.index });
      const view = new DataView(raw);
      const count = raw.byteLength / 17;
      this.times = new Float64Array(count);
      this.stamps = new Float64Array(count);
      this.keys = new Uint8Array(count);
      for (let i = 0; i < count; i++) {
        this.times[i] = view.getFloat64(i * 17, true);
        this.stamps[i] = view.getFloat64(i * 17 + 8, true);
        this.keys[i] = view.getUint8(i * 17 + 16);
      }
      if (!this.info.codec || typeof VideoDecoder === 'undefined') {
        this.fail('This camera cannot be played here.');
      } else {
        await this.chooseDecoder();
      }
    }

    // Works out how this camera's decoder is started under the current choice.
    async chooseDecoder() {
      if (this.problem) return;
      ({ config: this.config, fellBack: this.fellBack } = await decoderConfig(this.info.codec));
      this.refused = this.config === null;
      this.behind = false;
      this.watch = null;
      if (this.fellBack) log(`${this.info.label}: ${decoding} decoding refused, playing with automatic decoding`);
      if (this.refused) {
        log(`${this.info.label}: no decoder for ${this.info.codec}`);
        if (this.decoder && this.decoder.state !== 'closed') this.decoder.close();
        this.blank();
      }
      this.warn();
    }

    // The standing note on the camera: what is not as chosen or not as recorded. It stays
    // while the pictures play, unlike the note in the middle.
    warn() {
      const parts = [];
      if (this.fellBack) parts.push(`Playing with automatic decoding: this computer cannot use ${decoding} decoding for this camera.`);
      if (this.behind) {
        parts.push(`This computer cannot keep up with this camera: ${this.behind} pictures a second shown.`
          + (decoding === 'software' ? ' Software decoding is the slowest; choose another way in Settings.' : ''));
      }
      this.warning.textContent = parts.join(' ');
      this.warning.hidden = !parts.length;
    }

    // While playing at normal speed or slower, compares the pictures shown over a stretch
    // with the frames the camera recorded for it. A camera that falls short says so: a
    // decoder that is too slow drops pictures without any error.
    judge(wall) {
      // Not while the window is covered or the timer is stepping: then few pictures are
      // shown whatever the decoder does, and nobody is looking.
      if (!playing || speed > 1 || !this.visible || this.problem || this.refused || timerDriven || document.hidden) {
        this.watch = null;
        return;
      }
      if (!this.watch) {
        this.watch = { wall, at: nowMs, shown: this.shown };
        return;
      }
      if (wall - this.watch.wall < JUDGE_MS) return;
      const expected = this.frameAt(nowMs) - this.frameAt(this.watch.at);
      const got = this.shown - this.watch.shown;
      const seconds = (wall - this.watch.wall) / 1000;
      this.watch = { wall, at: nowMs, shown: this.shown };
      // Too few frames to tell: the camera ended, or the recording paused.
      if (expected < 12) return;
      // Harder to clear than to raise, so the note does not flicker.
      const short = got < expected * (this.behind ? 0.9 : 0.75);
      const rate = `${Math.round(got / seconds)} of ${Math.round(expected / seconds)}`;
      if (short && !this.behind) log(`${this.info.label}: cannot keep up, ${rate} pictures a second shown (${decoding} decoding)`);
      if (!short && this.behind) log(`${this.info.label}: keeping up again`);
      this.behind = short ? rate : false;
      this.warn();
    }

    fail(text) {
      this.problem = text;
      this.note.textContent = text;
      this.save.disabled = true;
    }

    get visible() {
      return active && (solo === null || solo === this.index);
    }

    startDecoder() {
      if (this.decoder && this.decoder.state !== 'closed') this.decoder.close();
      const generation = this.generation;
      this.fedSinceStart = 0;
      this.outputSinceStart = 0;
      this.decoder = new VideoDecoder({
        output: picture => {
          if (generation !== this.generation) return picture.close();
          this.outputSinceStart++;
          this.queue.push(picture);
        },
        error: problem => {
          if (generation === this.generation) this.fail(`This camera's video could not be decoded (${problem.message || problem}).`);
        },
      });
      this.decoder.configure(this.config);
    }

    // Index of the last frame at or before a moment, or -1.
    frameAt(ms) {
      let low = 0, high = this.times.length - 1, found = -1;
      while (low <= high) {
        const mid = (low + high) >> 1;
        if (this.times[mid] <= ms) { found = mid; low = mid + 1; } else { high = mid - 1; }
      }
      return found;
    }

    // Jumps to a moment: decoding restarts from the keyframe before it.
    jump(ms) {
      this.generation++;
      for (const picture of this.queue) picture.close();
      this.queue = [];
      this.fetching = false;
      this.watch = null;
      if (this.problem || this.refused || !this.times.length) return;
      // Past the camera's last frame there is nothing to decode. Starting at its last
      // keyframe would put a picture from before on screen for a moment.
      if (ms > this.times[this.times.length - 1] + 1000) {
        this.next = this.times.length;
        this.blank();
        return;
      }
      const target = this.frameAt(ms);
      let from = Math.max(target, 0);
      while (from > 0 && !(this.keys[from] & KEY)) from--;
      // Before the camera's first keyframe there is nothing to show yet.
      while (from < this.times.length && !(this.keys[from] & KEY)) from++;
      this.next = from;
      // Some H.265 frames right after a keyframe need pictures from before it.
      this.skipLeading = true;
      this.startDecoder();
      if (!this.has(ms)) this.blank();
    }

    // Whether the camera was recording at a moment (give or take a second at the end).
    has(ms) {
      return this.times.length > 0 && ms >= this.times[0] && ms <= this.times[this.times.length - 1] + 1000;
    }

    // Shows nothing, for a moment the camera has no video of. A picture left over from
    // another moment would look as if it belonged to this one.
    blank() {
      if (this.current) this.current.close();
      this.current = null;
      if (this.canvas.width) this.canvas.getContext('2d').clearRect(0, 0, this.canvas.width, this.canvas.height);
      this.note.textContent = this.refused ? 'This computer cannot play this camera.' : 'No video at this moment';
      this.save.disabled = true;
    }

    async pump() {
      if (this.fetching || this.problem || this.refused || !this.visible || !this.decoder || this.decoder.state !== 'configured') return;
      if (this.next >= this.times.length) return;
      if (this.times[this.next] - nowMs > AHEAD_MS * Math.max(1, speed)) return;
      if (this.decoder.decodeQueueSize > 6 || this.queue.length > 24) return;
      this.fetching = true;
      const generation = this.generation;
      const from = this.next;
      try {
        const raw = await invoke('camera_frames', { camera: this.index, from, count: BATCH });
        if (generation !== this.generation) return;
        const view = new DataView(raw);
        const count = view.getUint32(0, true);
        let at = 4;
        for (let i = 0; i < count; i++) {
          const length = view.getUint32(at, true);
          const data = new Uint8Array(raw, at + 4, length);
          at += 4 + length;
          const flags = this.keys[from + i];
          if (this.skipLeading && !(flags & KEY)) {
            if (flags & LEADING) continue;
            this.skipLeading = false;
          }
          this.decoder.decode(new EncodedVideoChunk({
            type: flags & KEY ? 'key' : 'delta',
            timestamp: stamp(this.stamps[from + i]),
            data,
          }));
          this.fedSinceStart++;
        }
        if (this.fedSinceStart >= STALL_FRAMES && this.outputSinceStart === 0) {
          this.decoder.close();
          const automatic = ACCELERATION.automatic;
          if (this.config.hardwareAcceleration !== automatic) {
            // The choice in Settings took frames and gave no picture: play without it.
            log(`${this.info.label}: ${decoding} decoding took ${this.fedSinceStart} frames and gave no picture, playing with automatic decoding`);
            this.config = { ...this.config, hardwareAcceleration: automatic };
            this.fellBack = true;
            // Judged again from here: it showed nothing only because of the decoder dropped.
            this.behind = false;
            this.warn();
            this.jump(nowMs);
          } else {
            log(`${this.info.label}: the decoder took ${this.fedSinceStart} frames and gave no picture`);
            this.refused = true;
            this.blank();
          }
          onChange();
          return;
        }
        this.next = from + count;
        if (count === 0) this.next = this.times.length;
      } catch (problem) {
        if (generation === this.generation) this.fail(`This camera's video could not be read (${problem}).`);
      } finally {
        if (generation === this.generation) this.fetching = false;
      }
    }

    // Shows the newest decoded picture whose moment has come.
    present() {
      const due = stamp(nowMs);
      let newest = null;
      while (this.queue.length && this.queue[0].timestamp <= due) {
        if (newest) newest.close();
        newest = this.queue.shift();
      }
      if (!newest) {
        // Playing on past the end of this camera's recording.
        if (this.current && !this.has(nowMs)) this.blank();
        return;
      }
      if (this.current) this.current.close();
      this.current = newest;
      this.shown++;
      this.note.textContent = '';
      this.save.disabled = false;
      this.draw();
    }

    // The picture on screen as a PNG at the camera's own size, with the moment it shows.
    async picture() {
      const picture = this.current;
      if (!picture) return null;
      const canvas = new OffscreenCanvas(picture.displayWidth, picture.displayHeight);
      canvas.getContext('2d').drawImage(picture, 0, 0);
      const blob = await canvas.convertToBlob({ type: 'image/png' });
      return { camera: this.index, timeMs: startMs + picture.timestamp / 1000, png: new Uint8Array(await blob.arrayBuffer()) };
    }

    fit() {
      const width = Math.round(this.canvas.clientWidth * devicePixelRatio);
      const height = Math.round(this.canvas.clientHeight * devicePixelRatio);
      if (!width || !height || (this.canvas.width === width && this.canvas.height === height)) return;
      this.canvas.width = width;
      this.canvas.height = height;
      this.draw();
    }

    draw() {
      const picture = this.current;
      if (!picture || !this.canvas.width) return;
      const context = this.canvas.getContext('2d');
      const scale = Math.min(this.canvas.width / picture.displayWidth, this.canvas.height / picture.displayHeight);
      const [w, h] = [picture.displayWidth * scale, picture.displayHeight * scale];
      context.clearRect(0, 0, this.canvas.width, this.canvas.height);
      context.drawImage(picture, (this.canvas.width - w) / 2, (this.canvas.height - h) / 2, w, h);
    }

    close() {
      this.generation++;
      for (const picture of this.queue) picture.close();
      if (this.current) this.current.close();
      if (this.decoder && this.decoder.state !== 'closed') this.decoder.close();
      this.box.remove();
    }
  }

  function layout() {
    const host = document.getElementById('tiles');
    const shown = solo === null ? tiles.length : 1;
    const columns = Math.ceil(Math.sqrt(shown));
    host.style.gridTemplateColumns = `repeat(${columns}, 1fr)`;
    host.style.gridTemplateRows = `repeat(${Math.ceil(shown / columns)}, 1fr)`;
    for (const tile of tiles) tile.box.hidden = solo !== null && solo !== tile.index;
  }

  function setSolo(index) {
    solo = index;
    layout();
    // Cameras that were hidden have fallen behind; bring them to the moment shown.
    for (const tile of tiles) if (tile.visible) tile.jump(nowMs);
    onChange();
  }

  function seek(ms) {
    nowMs = Math.min(Math.max(ms, startMs), endMs);
    if (playing) anchor = { wall: performance.now(), time: nowMs };
    for (const tile of tiles) if (tile.visible) tile.jump(nowMs);
    onChange();
  }

  function play() {
    if (!tiles.length) return;
    if (nowMs >= endMs) seek(startMs);
    playing = true;
    anchor = { wall: performance.now(), time: nowMs };
    onChange();
  }

  function pause() {
    playing = false;
    onChange();
  }

  let lastStep = 0;         // when the clock was last moved on
  let timerSteps = 0;       // steps the timer below had to make, for checking playback
  let timerDriven = false;  // the last step came from the timer, not from drawing

  // Moves the clock on and gives every camera its turn.
  function step() {
    lastStep = performance.now();
    if (!active) return;
    if (playing) {
      nowMs = anchor.time + (lastStep - anchor.wall) * speed;
      if (nowMs >= endMs) {
        nowMs = endMs;
        playing = false;
      }
      onChange();
    }
    for (const tile of tiles) {
      tile.pump();
      tile.present();
      tile.judge(lastStep);
    }
  }

  function tick() {
    rafId = requestAnimationFrame(tick);
    timerDriven = false;
    step();
  }

  // The web view calls `tick` only while it draws the window, and may stop without a word
  // (a window that is covered, or not yet on screen). Playing was then seen to stand still
  // with no error. A timer keeps the clock and the cameras going, and says so in the log.
  setInterval(() => {
    const late = performance.now() - lastStep;
    if (!rafId || !active || late < 250) return;
    if (timerSteps++ % 50 === 0) log(`no draw callback for ${Math.round(late)} ms (page ${document.visibilityState}, ${playing ? 'playing' : 'paused'}); stepping from a timer`);
    timerDriven = true;
    step();
  }, 100);

  return {
    SPEEDS,

    // Shows the cameras of newly read recordings. `scan` is what the program found.
    async open(scan) {
      for (const tile of tiles) tile.close();
      const host = document.getElementById('tiles');
      tiles = scan.cameras.map((info, index) => new Tile(index, info, host));
      [startMs, endMs, nowMs, playing, solo] = [scan.firstMs, scan.lastMs, scan.firstMs, false, null];
      layout();
      await Promise.all(tiles.map(tile => tile.load()));
      if (active) seek(nowMs);
      if (!rafId) tick();
    },

    close() {
      for (const tile of tiles) tile.close();
      tiles = [];
      playing = false;
    },

    // Called when the View tab is shown or hidden.
    setActive(on) {
      active = on;
      if (on) seek(nowMs); else playing = false;
      onChange();
    },

    onChange(callback) { onChange = callback; },
    onSavePicture(callback) { onSave = callback; },
    seek,
    play,
    pause,
    toggle() { playing ? pause() : play(); },
    step(ms) { seek(nowMs + ms); },
    decoderConfig,

    // Changes how video is decoded (automatic, hardware or software) and restarts every
    // camera's decoder at the moment shown.
    async setDecoding(choice) {
      decoding = ACCELERATION[choice] ? choice : 'automatic';
      await Promise.all(tiles.map(tile => tile.chooseDecoder()));
      if (active) seek(nowMs);
      onChange();
    },

    setSpeed(value) {
      speed = value;
      if (playing) anchor = { wall: performance.now(), time: nowMs };
      onChange();
    },
    leaveSolo() { if (solo !== null) setSolo(null); },

    // PNGs of what the cameras on screen are showing now, or of one camera.
    async pictures(camera) {
      const chosen = tiles.filter(tile => (camera === undefined ? tile.visible : tile.index === camera));
      const taken = await Promise.all(chosen.map(tile => tile.picture()));
      return taken.filter(Boolean);
    },

    // What each camera has done so far, for checking playback.
    report() {
      return tiles.map(tile => ({
        camera: tile.info.label, frames: tile.times.length, fed: tile.next, shown: tile.shown, waiting: tile.queue.length, problem: tile.problem,
        asked: tile.config ? tile.config.hardwareAcceleration : null, refused: tile.refused, fellBack: tile.fellBack, behind: tile.behind,
        warning: tile.warning.textContent,
      }));
    },

    get state() {
      const showing = tiles.filter(tile => tile.visible && tile.current).length;
      const count = what => tiles.filter(tile => tile[what]).length;
      return {
        startMs, endMs, nowMs, playing, speed, solo, cameras: tiles.length, showing, decoding,
        refused: count('refused'), fellBack: count('fellBack'), behind: count('behind'),
        timerSteps, page: document.visibilityState,
      };
    },
  };
})();
