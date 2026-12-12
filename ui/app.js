// The page behind the window. It keeps what the person has chosen, asks the program to
// read and convert, and draws the result. It never touches files itself.

const { invoke, Channel } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = id => document.getElementById(id);

window.addEventListener('error', e => invoke('page_error', { message: `${e.message} (${e.filename}:${e.lineno})` }));
window.addEventListener('unhandledrejection', e => invoke('page_error', { message: String(e.reason) }));

const os = /Mac/.test(navigator.userAgent) ? 'macos' : /Windows/.test(navigator.userAgent) ? 'windows' : 'linux';
document.documentElement.dataset.os = os;
const fileBrowser = { macos: 'Finder', windows: 'File Explorer', linux: 'Files' }[os];

const state = {
  tab: 'convert',       // which of Convert and View is showing
  inputs: [],
  queued: [],           // dropped while reading; read once the current read ends
  notices: [],          // what could not be added, shown with the problems
  reading: false,
  readingCount: null,   // [done, total] while reading
  scan: null,           // what the recordings hold
  scanError: null,
  clips: newClips(),    // the parts marked in the viewer
  out: { path: '', chosen: false },   // where this set's videos go; chosen = picked for this set
  options: { join: true, split: false, splitGb: 1, range: false, start: '', end: '', smaller: false, codec: 'h265' },
  rangeDefault: { start: '', end: '' },  // what the range fields were last filled with
  thumbs: new Map(),    // camera number -> its drawn thumbnail
  job: null,            // { done, total } while converting
  result: null,         // the last conversion's outcome
  failure: null,        // why the last conversion stopped
  log: [],
};

// Words and numbers

const plural = (n, one, many) => `${n} ${n === 1 ? one : many}`;

function length(seconds) {
  const s = Math.round(seconds);
  if (s < 60) return `${s} s`;
  if (s < 3600) return s % 60 ? `${Math.floor(s / 60)} min ${s % 60} s` : `${s / 60} min`;
  return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`;
}

function size(bytes) {
  if (bytes >= 1e9) return `${(bytes / 1e9).toFixed(2)} GB`;
  if (bytes >= 1e6) return `${(bytes / 1e6).toFixed(0)} MB`;
  return `${Math.max(1, Math.round(bytes / 1e3))} KB`;
}

// "2026-01-02 03:04:05" -> "2 Jan 2026"
function day(text) {
  const [y, m, d] = text.slice(0, 10).split('-').map(Number);
  return `${d} ${['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'][m - 1]} ${y}`;
}
const clock = text => text.slice(11);

const minute = text => text.slice(11, 16);

// When the recordings were made: "28 Oct 2026, 23:34 to 00:02 the next day".
function when(first, last) {
  if (first.slice(0, 10) === last.slice(0, 10)) return `${day(first)}, ${minute(first)} to ${minute(last)}`;
  const next = new Date(first.slice(0, 10) + 'T00:00:00Z');
  next.setUTCDate(next.getUTCDate() + 1);
  const nextDay = next.toISOString().slice(0, 10) === last.slice(0, 10);
  return `${day(first)}, ${minute(first)} to ${minute(last)} ${nextDay ? 'the next day' : 'on ' + day(last)}`;
}

const folderName = path => path.split(/[\\/]/).filter(Boolean).slice(-2).join(' › ');

// Reads a time the way the program does (timeutil::parse), so a mistake shows here and not
// after Convert. Returns whole seconds since 1970 UTC, or null.
function parseTime(text) {
  const t = text.trim();
  // With an offset: seconds are needed, a fraction is allowed and ignored.
  // Without one: seconds are optional and the time is UTC.
  const m = /^(\d{4})-(\d{2})-(\d{2})[Tt ](\d{2}):(\d{2}):(\d{2})(?:\.\d+)?([Zz]|[+-]\d{2}:\d{2})$/.exec(t)
    || /^(\d{4})-(\d{1,2})-(\d{1,2})[T ](\d{1,2}):(\d{1,2})(?::(\d{1,2}))?$/.exec(t);
  if (!m) return null;
  const [year, month, dayOfMonth, hour, min, sec] = m.slice(1, 7).map(n => Number(n || 0));
  if (year < 1970 || month < 1 || month > 12 || hour > 23 || min > 59 || sec > 60) return null;
  if (dayOfMonth < 1 || dayOfMonth > new Date(Date.UTC(year, month, 0)).getUTCDate()) return null;
  let offset = 0;
  if (m[7] && !/^[Zz]$/.test(m[7])) {
    const [oh, om] = m[7].slice(1).split(':').map(Number);
    if (oh > 23 || om > 59) return null;
    offset = (m[7][0] === '-' ? -1 : 1) * (oh * 60 + om) * 60;
  }
  const seconds = Date.UTC(year, month - 1, dayOfMonth, hour, min, sec) / 1000 - offset;
  return seconds < 0 ? null : seconds;
}

function rangeProblem() {
  const { range, start, end } = state.options;
  if (!range) return null;
  for (const [name, text] of [['From', start], ['To', end]]) {
    if (text.trim() && parseTime(text) === null) return `${name}: write the time like 2026-01-02 03:04:05.`;
  }
  if (start.trim() && end.trim() && parseTime(end) <= parseTime(start)) return 'The end must be after the start.';
  return null;
}

// How many videos the current choices will make.
function videoCount() {
  if (!state.scan) return 0;
  const recordings = state.scan.cameras.filter(c => c.kind === 'recording');
  return state.options.join ? recordings.length : recordings.reduce((n, c) => n + c.files, 0);
}

// "53 recordings", "2 videos", or "53 recordings and 2 videos": what was opened.
function opened(scan) {
  const videos = scan.cameras.filter(camera => camera.kind === 'video').length;
  const recordings = scan.recordings - videos;
  const parts = [];
  if (recordings) parts.push(plural(recordings, 'recording', 'recordings'));
  if (videos) parts.push(plural(videos, 'video', 'videos'));
  return parts.join(' and ');
}

// Reading recordings

async function addInputs(paths) {
  if (state.job) return;
  const fresh = paths.filter(p => !state.inputs.includes(p) && !state.queued.includes(p));
  if (!fresh.length) return;
  // A drop during a read waits its turn: the read then starts again with everything.
  state.queued.push(...fresh);
  if (!state.reading) await read();
}

// The range follows the recordings, unless the person typed times of their own.
function refreshRange(scan) {
  const { options, rangeDefault } = state;
  if (!options.start || options.start === rangeDefault.start) options.start = scan.first;
  if (!options.end || options.end === rangeDefault.end) options.end = scan.last;
  state.rangeDefault = { start: scan.first, end: scan.last };
}

async function read() {
  state.reading = true;
  state.notices = [];
  let changed = false;
  while (state.queued.length) {
    const added = state.queued.splice(0);
    const inputs = [...state.inputs, ...added];
    state.readingCount = null;
    render();
    try {
      const scan = await invoke('scan_recordings', { inputs });
      Object.assign(state, { inputs, scan, scanError: null, result: null, failure: null, log: [], thumbs: new Map() });
      refreshRange(scan);
      changed = true;
      // Stop means stop: what was dropped meanwhile is not read either.
      if (scan.stopped) state.queued = [];
    } catch (problem) {
      // Whatever was open before stays open.
      if (state.scan) {
        const names = added.map(p => p.split(/[\\/]/).filter(Boolean).pop() || p).join(', ');
        state.notices.push(`Could not add ${names}: ${problem}`);
      } else {
        state.scanError = String(problem);
      }
    }
  }
  state.reading = false;
  if (changed) state.out = await invoke('out_dir');
  if (changed) state.clips = newClips();
  if (changed) await Viewer.open(state.scan);
  else if (!state.scan) Viewer.close();
  Viewer.setActive(state.tab === 'view' && Boolean(state.scan));
  render();
  if (changed) drawThumbnails();
}

function clear() {
  invoke('use_default_out_dir');
  Object.assign(state, { inputs: [], queued: [], notices: [], scan: null, scanError: null, result: null, failure: null, log: [], thumbs: new Map() });
  state.options.start = state.options.end = '';
  state.rangeDefault = { start: '', end: '' };
  Viewer.close();
  Viewer.setActive(false);
  render();
}

function setTab(tab) {
  state.tab = tab;
  Viewer.setActive(tab === 'view' && Boolean(state.scan));
  render();
}

// Decodes one keyframe with the web view's own decoder, which is closed when done.
async function decodePicture(codec, data) {
  const { config } = await Viewer.decoderConfig(codec);
  if (!config) throw new Error('this computer has no decoder for it');
  return new Promise((resolve, reject) => {
    const decoder = new VideoDecoder({ output: resolve, error: reject });
    const finish = () => { if (decoder.state !== 'closed') decoder.close(); };
    try {
      decoder.configure(config);
      decoder.decode(new EncodedVideoChunk({ type: 'key', timestamp: 0, data }));
    } catch (problem) {
      finish();
      reject(problem);
      return;
    }
    // The picture arrives before the flush ends; if it did not, the flush ending says so.
    decoder.flush().then(() => reject(new Error('no picture came out')), reject).finally(finish);
  });
}

// Each camera's first picture. Drawn once per scan; render() puts it back whenever the
// rows are rebuilt.
async function drawThumbnails() {
  if (typeof VideoDecoder === 'undefined') return;
  const scan = state.scan;
  for (const [index, camera] of scan.cameras.entries()) {
    if (!camera.codec) continue;
    try {
      const data = await invoke('keyframe', { camera: index });
      if (!data.byteLength) continue;
      const picture = await decodePicture(camera.codec, data);
      const canvas = document.createElement('canvas');
      canvas.width = 224;
      canvas.height = 126;
      try {
        // Fill the thumbnail, cropping whatever does not fit its shape.
        const scale = Math.max(canvas.width / picture.displayWidth, canvas.height / picture.displayHeight);
        const [w, h] = [picture.displayWidth * scale, picture.displayHeight * scale];
        canvas.getContext('2d').drawImage(picture, (canvas.width - w) / 2, (canvas.height - h) / 2, w, h);
      } finally {
        picture.close();
      }
      // Other recordings may have been opened meanwhile; this picture belongs to the old ones.
      if (scan !== state.scan) return;
      state.thumbs.set(index, canvas);
      document.querySelector(`[data-thumb="${index}"]`)?.replaceChildren(canvas);
    } catch (problem) {
      invoke('page_error', { message: `thumbnail for ${camera.label}: ${problem}` });
    }
  }
}

// Converting

async function convert() {
  if (state.job || state.reading || !state.scan || state.scan.stopped || rangeProblem()) return;
  Object.assign(state, { job: { done: 0, total: state.scan.recordings }, result: null, failure: null, log: [] });
  render();
  const events = new Channel();
  events.onmessage = event => {
    if (event.kind === 'log') state.log.push(event.line);
    if (event.kind === 'progress') state.job = { done: event.done, total: event.total };
    renderFooter();
  };
  const { join, split, splitGb, range, start, end, smaller, codec } = state.options;
  try {
    state.result = await invoke('convert_recordings', {
      request: {
        inputs: state.inputs,
        join,
        splitGb: split ? Number(splitGb) : null,
        start: range ? start : null,
        end: range ? end : null,
        smaller: smaller ? { codec } : null,
      },
      onEvent: events,
    });
  } catch (problem) {
    state.failure = String(problem);
  }
  state.job = null;
  render();
}

// Drawing

function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function renderCamera(camera, index) {
  const row = el('li', 'camera');
  const thumb = el('div', 'thumb', camera.codec ? '' : 'No picture');
  thumb.dataset.thumb = index;
  if (state.thumbs.has(index)) thumb.replaceChildren(state.thumbs.get(index));
  const text = el('div', 'camera-text');
  text.append(el('div', 'camera-name', camera.label));
  const source = camera.kind === 'video' ? 'Video' : plural(camera.files, 'recording', 'recordings');
  text.append(el('div', 'camera-when', `${source}, ${clock(camera.first)} to ${clock(camera.last)}`));

  const videos = state.result && camera.kind !== 'video' ? state.result.videos.filter(v => v.camera === camera.label) : [];
  if (camera.kind === 'video') {
    text.append(el('div', 'camera-state saved', 'Already a video'));
  } else if (videos.length) {
    const line = el('div', 'camera-state saved');
    const name = videos.length === 1 ? videos[0].fileName : `${videos.length} videos`;
    line.append(el('span', 'tick', '✓'), el('span', 'file', `Saved as ${name}`));
    const show = el('button', 'link', `Show in ${fileBrowser}`);
    show.onclick = () => invoke('reveal', { path: videos[0].path });
    line.append(show);
    text.append(line);
    // Anything short of a plain OK is said in full, such as frames that were left out.
    for (const status of new Set(videos.map(v => v.status).filter(s => s !== 'OK'))) {
      text.append(el('div', 'camera-state warn', status.replace(/^OK \((.*)\)$/, '$1')));
    }
  } else if (camera.cutOffFiles) {
    const what = camera.cutOffFiles === 1 ? 'One recording was cut off' : `${camera.cutOffFiles} recordings were cut off`;
    text.append(el('div', 'camera-state warn', `${what}; everything before the cut is kept.`));
  }

  const numbers = el('div', 'camera-size');
  numbers.append(el('div', 'camera-length', length(camera.seconds)));
  numbers.append(el('div', 'camera-bytes', size(camera.bytes)));
  row.append(thumb, text, numbers);
  return row;
}

function renderFooter() {
  const { job, result, failure, scan } = state;
  $('footer').hidden = !scan || state.tab !== 'convert';
  if (!scan) return;

  $('out-dir-name').textContent = folderName(state.out.path);
  $('out-dir').title = state.out.path;
  $('out-dir-default').hidden = !state.out.chosen;
  for (const id of ['out-dir', 'out-dir-default', 'open-options']) $(id).disabled = Boolean(job);

  const notes = [];
  if (!state.options.join) notes.push('one video per file');
  if (state.options.split) notes.push(`split at ${state.options.splitGb} GB`);
  if (state.options.range) notes.push('part of the recording');
  if (state.options.smaller) notes.push(`smaller, ${state.options.codec === 'h265' ? 'H.265' : 'H.264'}`);
  $('options-note').textContent = notes.join(', ');

  $('progress').hidden = !job;
  if (job) {
    $('progress-fill').style.width = `${job.total ? (100 * job.done) / job.total : 0}%`;
    const counted = `${job.done} of ${plural(job.total, 'recording', 'recordings')}`;
    $('progress-text').textContent = state.options.smaller ? `${counted}. Re-encoding takes a while.` : counted;
  }
  $('cancel').hidden = !job;

  const outcome = $('outcome');
  outcome.className = 'caption';
  outcome.textContent = '';
  if (!job && failure) {
    outcome.textContent = `Stopped: ${failure}`;
    outcome.classList.add('bad');
  } else if (!job && result) {
    if (result.cancelled) {
      outcome.textContent = 'Cancelled. Unfinished videos were removed.';
    } else {
      outcome.textContent = `${plural(result.videos.length, 'video', 'videos')} saved`;
      outcome.classList.add(result.videos.length ? 'good' : 'bad');
    }
  }

  const saved = !job && result && !result.cancelled && result.videos.length > 0;
  $('show').hidden = !saved;
  $('show').textContent = `Show in ${fileBrowser}`;
  // Once the videos are saved, showing them is the next thing to do.
  $('show').classList.toggle('primary', saved);
  $('convert').hidden = Boolean(job);
  $('convert').classList.toggle('primary', !saved);
  $('convert').textContent = saved ? 'Convert Again' : `Convert ${plural(videoCount(), 'Video', 'Videos')}`;
  $('convert').disabled = !videoCount() || scan.stopped || state.reading || Boolean(rangeProblem());
}

function render() {
  const { scan, reading } = state;
  const viewing = state.tab === 'view';
  $('tab-convert').classList.toggle('on', !viewing);
  $('tab-view').classList.toggle('on', viewing);
  $('empty').hidden = reading || Boolean(scan);
  $('reading').hidden = !reading;
  $('list').hidden = reading || !scan || viewing;
  $('viewer').hidden = reading || !scan || !viewing;
  $('transport').hidden = reading || !scan || !viewing;
  $('content').classList.toggle('viewing', viewing && Boolean(scan) && !reading);
  for (const id of ['add-folder', 'add-files']) $(id).disabled = reading || Boolean(state.job);

  if (reading) {
    $('reading-count').textContent = state.readingCount
      ? `${state.readingCount[0]} of ${plural(state.readingCount[1], 'recording', 'recordings')}`
      : 'Looking for cameras';
  }
  // Convert makes videos from recordings; View plays recordings and videos alike.
  $('empty-title').textContent = viewing ? 'Drop recordings or videos here' : 'Drop recordings here';
  $('empty').querySelector('p').textContent = state.scanError
    ? `That could not be used: ${state.scanError}.`
    : viewing
      ? 'Drop .mcap recordings or .mp4 videos, or a folder of them. Every camera plays side by side.'
      : 'Drop a folder of .mcap recordings, or single files. Each camera becomes one video.';

  if (scan) {
    $('headline').textContent = scan.cameras.length
      ? (scan.stopped ? `${plural(scan.cameras.length, 'camera', 'cameras')} so far` : plural(scan.cameras.length, 'camera', 'cameras'))
      : 'No camera video found';
    $('subline').textContent = scan.stopped
      ? 'Reading was stopped, so some recordings are missing from this list. Choose Remove All and add them again to convert.'
      : scan.cameras.length
        ? `${opened(scan)}. ${when(scan.first, scan.last)} UTC`
        : `${plural(scan.recordings, 'recording was', 'recordings were')} read.`;
    $('clear').disabled = Boolean(state.job);
    $('cameras').replaceChildren(...scan.cameras.map(renderCamera));
    $('cameras').hidden = !scan.cameras.length;

    const problems = [...state.notices, ...scan.problems, ...(state.result ? state.result.problems : [])];
    $('problems').hidden = !problems.length;
    $('problems-title').textContent = plural(problems.length, 'problem', 'problems');
    $('problem-list').replaceChildren(...[...new Set(problems)].map(p => el('li', '', p)));

    $('details').hidden = !state.log.length;
    $('log').textContent = state.log.join('\n');
  }
  renderFooter();
}

// The bar under the cameras: play, the moment shown, the timeline, speed.

const utcClock = ms => new Date(ms).toISOString().slice(11, 19);
let dragging = false;       // the timeline is being dragged
let resumeAfterDrag = false;

function renderTransport() {
  const { startMs, endMs, nowMs, playing, speed } = Viewer.state;
  // These are SVG elements, which have no `hidden` property; the attribute does the work.
  $('play-icon').toggleAttribute('hidden', playing);
  $('pause-icon').toggleAttribute('hidden', !playing);
  $('play').setAttribute('aria-label', playing ? 'Pause' : 'Play');
  $('clock').textContent = `${utcClock(nowMs)} UTC`;
  $('clock-end').textContent = utcClock(endMs);
  if (!dragging) $('timeline').value = endMs > startMs ? (nowMs - startMs) / (endMs - startMs) : 0;
  $('speed').value = speed;
  const { solo, cameras, showing } = Viewer.state;
  $('save-picture').textContent = cameras > 1 && solo === null ? 'Save All Pictures' : 'Save Picture';
  $('save-picture').disabled = showing === 0;
  renderClip();
}

function timelineMoment() {
  const { startMs, endMs } = Viewer.state;
  return startMs + Number($('timeline').value) * (endMs - startMs);
}

// Marking parts of the recordings and saving them as videos. Each clip is a band under the
// timeline; the selected one has handles that can be dragged, and while one is dragged
// every camera shows the frame at the handle.

function newClips() {
  return { ranges: [], selected: null, join: false, saving: false };
}

const CLIP_MS = 10000;      // a new clip's length
const SHORTEST_MS = 100;    // a clip is never shorter than this

function recordingsOpen() {
  // Clips are cut from recordings; with only videos open there is nothing to cut from.
  return Boolean(state.scan) && state.scan.cameras.some(camera => camera.kind !== 'video');
}

function renderClip() {
  const { ranges, selected, saving } = state.clips;
  const { startMs, endMs } = Viewer.state;
  document.querySelector('.clip-buttons').hidden = !recordingsOpen();
  // The bar has one row or two; the cameras and the saved note sit above it.
  const bar = $('transport');
  if (!bar.hidden) document.documentElement.style.setProperty('--transport-height', `${bar.offsetHeight}px`);
  const range = selected === null ? null : ranges[selected];
  $('clip-start').textContent = range ? `Start ${utcClock(range.start)}` : 'Set Start';
  $('clip-end').textContent = range ? `End ${utcClock(range.end)}` : 'Set End';
  $('clip-remove').hidden = !range;
  $('clip-join-box').hidden = ranges.length < 2;
  $('clip-join').checked = state.clips.join;
  $('save-clip').disabled = saving || ranges.length === 0;
  $('save-clip').textContent = saving ? 'Saving…' : ranges.length > 1 ? `Save ${ranges.length} Clips` : 'Save Clip';
  const host = $('clip-bands');
  host.replaceChildren();
  if (endMs <= startMs) return;
  const at = ms => `${(100 * (ms - startMs)) / (endMs - startMs)}%`;
  ranges.forEach((r, index) => {
    const band = el('div', index === selected ? 'clip-band selected' : 'clip-band');
    band.style.left = at(r.start);
    band.style.width = `calc(${at(r.end)} - ${at(r.start)})`;
    band.title = `${utcClock(r.start)} to ${utcClock(r.end)}`;
    band.onpointerdown = event => {
      if (event.target !== band) return;
      selectClip(index);
      Viewer.seek(r.start);
    };
    if (index === selected) {
      for (const which of ['start', 'end']) {
        const handle = el('span', `clip-handle ${which}`);
        handle.title = which === 'start' ? 'Drag to move the start' : 'Drag to move the end';
        handle.onpointerdown = event => dragHandle(event, index, which);
        band.append(handle);
      }
    }
    host.append(band);
  });
}

function selectClip(index) {
  state.clips.selected = index;
  renderClip();
}

// Moves one end of a clip to `ms`, keeping the clip inside the recordings and at least
// SHORTEST_MS long.
function moveClipEnd(range, which, ms) {
  const { startMs, endMs } = Viewer.state;
  if (which === 'start') range.start = Math.max(startMs, Math.min(ms, range.end - SHORTEST_MS));
  else range.end = Math.min(endMs, Math.max(ms, range.start + SHORTEST_MS));
}

// Dragging a handle moves that end of the clip and shows its frame on every camera. The
// bands are redrawn as it moves, replacing the handle, so the drag is followed on the
// window rather than on the handle.
function dragHandle(event, index, which) {
  event.preventDefault();
  event.stopPropagation();
  const wasPlaying = Viewer.state.playing;
  Viewer.pause();
  const box = $('clip-bands').getBoundingClientRect();
  const range = state.clips.ranges[index];
  const move = e => {
    const { startMs, endMs } = Viewer.state;
    const t = Math.min(1, Math.max(0, (e.clientX - box.left) / box.width));
    moveClipEnd(range, which, startMs + t * (endMs - startMs));
    Viewer.seek(range[which]);
    renderClip();
  };
  const end = () => {
    window.removeEventListener('pointermove', move);
    window.removeEventListener('pointerup', end);
    window.removeEventListener('pointercancel', end);
    if (wasPlaying) Viewer.play();
  };
  window.addEventListener('pointermove', move);
  window.addEventListener('pointerup', end);
  window.addEventListener('pointercancel', end);
}

// A new clip at the moment shown, CLIP_MS long or to the end of the recordings.
function addClip() {
  const { nowMs, startMs, endMs } = Viewer.state;
  let start = nowMs;
  const end = Math.min(endMs, start + CLIP_MS);
  if (end - start < SHORTEST_MS) start = Math.max(startMs, end - CLIP_MS);
  state.clips.ranges.push({ start, end });
  selectClip(state.clips.ranges.length - 1);
}

// Sets the selected clip's start or end to the moment shown; with no clip selected, makes
// one there first.
function markClip(which) {
  if (state.clips.selected === null) addClip();
  const range = state.clips.ranges[state.clips.selected];
  const now = Viewer.state.nowMs;
  const length = range.end - range.start;
  // Moving an end past the other moves the other along, so the clip keeps its length.
  if (which === 'start' && now >= range.end) range.end = Math.min(Viewer.state.endMs, now + length);
  if (which === 'end' && now <= range.start) range.start = Math.max(Viewer.state.startMs, now - length);
  moveClipEnd(range, which, now);
  renderClip();
}

function removeClip() {
  const { selected, ranges } = state.clips;
  if (selected === null) return;
  ranges.splice(selected, 1);
  state.clips.selected = null;
  renderClip();
}

async function saveClip() {
  const clips = state.clips;
  if (clips.saving || clips.ranges.length === 0) return;
  clips.saving = true;
  renderClip();
  try {
    const { smaller, codec } = state.options;
    const result = await invoke('save_clips', {
      ranges: clips.ranges.map(r => [r.start, r.end]),
      join: clips.join && clips.ranges.length > 1,
      smaller: smaller ? { codec } : null,
    });
    const saved = result.videos.length;
    const text = saved ? `${plural(saved, 'video', 'videos')} saved` : `Nothing was saved: ${result.problems[0] || 'no video in those parts'}`;
    showNote(text, saved ? result.videos[0].path : null);
  } catch (problem) {
    showNote(`The clips could not be saved: ${problem}`, null);
  }
  clips.saving = false;
  renderClip();
}

// A short confirmation above the bottom bar, with a way to see the file when there is one.
function showNote(text, path) {
  $('saved-text').textContent = text;
  $('saved-show').hidden = !path;
  $('saved-show').textContent = `Show in ${fileBrowser}`;
  $('saved-show').onclick = () => invoke('reveal', { path });
  $('saved-note').hidden = false;
  clearTimeout(savedNoteTimer);
  savedNoteTimer = setTimeout(() => { $('saved-note').hidden = true; }, 6000);
}

// Saves what the cameras on screen are showing as PNG files, in a "pictures" folder
// beside the videos.
let savedNoteTimer = 0;

// With a camera number, only that camera's picture is saved.
async function savePictures(camera) {
  const pictures = await Viewer.pictures(camera);
  if (!pictures.length) return [];
  const paths = [];
  for (const picture of pictures) {
    paths.push(await invoke('save_picture', picture.png, {
      headers: { camera: String(picture.camera), time: String(Math.round(picture.timeMs)) },
    }));
  }
  showNote(`${plural(paths.length, 'picture', 'pictures')} saved`, paths[0]);
  return paths;
}

// Choosing files and folders

async function choose(directory) {
  const picked = await invoke('plugin:dialog|open', {
    options: {
      directory,
      multiple: true,
      title: directory ? 'Choose folders of recordings or videos' : 'Choose recordings or videos',
      filters: directory ? [] : [{ name: 'Recordings and videos', extensions: ['mcap', 'mp4'] }],
    },
  });
  if (picked) addInputs([].concat(picked).map(p => (typeof p === 'string' ? p : p.path)));
}

// The program picks and remembers folders; the page only shows where things will go.
async function chooseOutDir() {
  const out = await invoke('choose_out_dir');
  if (out) setOut(out);
}

function setOut(out) {
  state.out = out;
  // A different folder means the last result no longer says where the videos are.
  state.result = null;
  state.failure = null;
  render();
}

// Settings: where everything is saved from now on.

async function openSettings() {
  showSettings(await invoke('settings'));
  $('settings').showModal();
}

function showSettings(settings) {
  const place = settings.saveLocation;
  $('save-beside').checked = !place;
  $('save-place').checked = Boolean(place);
  $('save-location').textContent = place || 'No folder chosen yet';
  for (const choice of document.querySelectorAll('input[name="decoding"]')) choice.checked = choice.value === settings.decoding;
  showDecodingNote();
  $('settings-problem').hidden = true;
}

// Says so when this computer does not do what was chosen for every camera.
function showDecodingNote() {
  const { fellBack, refused, decoding } = Viewer.state;
  const notes = [];
  if (fellBack) notes.push(`This computer cannot use ${decoding} decoding for ${plural(fellBack, 'camera', 'cameras')}, so ${fellBack === 1 ? 'it plays' : 'they play'} with automatic decoding.`);
  if (refused) notes.push(`${plural(refused, 'camera', 'cameras')} cannot be played on this computer.`);
  $('decoding-note').hidden = !notes.length;
  $('decoding-note').textContent = notes.join(' ');
}

async function changeDecoding(choice) {
  try {
    const settings = await invoke('set_decoding', { decoding: choice });
    await Viewer.setDecoding(settings.decoding);
    showSettings(settings);
  } catch (problem) {
    $('settings-problem').textContent = `That could not be saved: ${problem}.`;
    $('settings-problem').hidden = false;
  }
}

async function changeSaveLocation(command) {
  try {
    const settings = await invoke(command);
    // Null means the folder dialog was closed without choosing; show what is still set.
    showSettings(settings || await invoke('settings'));
    if (state.scan) setOut(await invoke('out_dir'));
  } catch (problem) {
    $('settings-problem').textContent = `That could not be saved: ${problem}.`;
    $('settings-problem').hidden = false;
  }
}

// Options

function openOptions() {
  const o = state.options;
  $('join').checked = o.join;
  $('split').checked = o.split;
  $('split-gb').value = o.splitGb;
  $('range').checked = o.range;
  $('smaller').checked = o.smaller;
  $('smaller-codec').value = o.codec;
  $('start').value = o.start;
  $('end').value = o.end;
  syncOptions();
  $('options').showModal();
}

function syncOptions() {
  Object.assign(state.options, {
    join: $('join').checked,
    split: $('split').checked,
    splitGb: Math.max(0.1, Number($('split-gb').value) || 1),
    range: $('range').checked,
    start: $('start').value,
    end: $('end').value,
    smaller: $('smaller').checked,
    codec: $('smaller-codec').value,
  });
  $('smaller-fields').hidden = !state.options.smaller;
  $('range-fields').hidden = !state.options.range;
  const problem = rangeProblem();
  $('range-problem').hidden = !problem;
  $('range-problem').textContent = problem || '';
  // New choices mean the last result no longer describes what Convert will do.
  state.result = null;
  state.failure = null;
  render();
}

// Wiring

$('add-folder').onclick = $('choose-folder').onclick = () => choose(true);
$('add-files').onclick = $('choose-files').onclick = () => choose(false);
$('clear').onclick = clear;
$('tab-convert').onclick = () => setTab('convert');
$('tab-view').onclick = () => setTab('view');

for (const speed of Viewer.SPEEDS) $('speed').add(new Option(`${speed}×`, speed));
Viewer.onChange(renderTransport);
$('play').onclick = () => Viewer.toggle();
$('save-picture').onclick = () => savePictures();
$('clip-add').onclick = addClip;
$('clip-start').onclick = () => markClip('start');
$('clip-end').onclick = () => markClip('end');
$('clip-remove').onclick = removeClip;
$('clip-join').onchange = () => { state.clips.join = $('clip-join').checked; };
$('save-clip').onclick = saveClip;
Viewer.onSavePicture(camera => savePictures(camera));
$('speed').onchange = () => Viewer.setSpeed(Number($('speed').value));
$('timeline').oninput = () => {
  if (!dragging) {
    dragging = true;
    resumeAfterDrag = Viewer.state.playing;
    Viewer.pause();
  }
  Viewer.seek(timelineMoment());
};
$('timeline').onchange = () => {
  dragging = false;
  if (resumeAfterDrag) Viewer.play();
};

document.addEventListener('keydown', event => {
  if (state.tab !== 'view' || !state.scan || document.querySelector('dialog[open]')) return;
  const step = event.shiftKey ? 10000 : 1000;
  if (event.key === ' ') Viewer.toggle();
  else if (event.key === 'ArrowLeft') Viewer.step(-step);
  else if (event.key === 'ArrowRight') Viewer.step(step);
  else if (event.key === 'Escape') Viewer.leaveSolo();
  else if ((event.key === 'i' || event.key === 'I') && recordingsOpen()) markClip('start');
  else if ((event.key === 'o' || event.key === 'O') && recordingsOpen()) markClip('end');
  else if ((event.key === 'Delete' || event.key === 'Backspace') && state.clips.selected !== null) removeClip();
  else return;
  event.preventDefault();
});
$('stop-reading').onclick = () => invoke('cancel');
$('out-dir').onclick = chooseOutDir;
$('out-dir-default').onclick = async () => setOut(await invoke('use_default_out_dir'));
$('save-beside').onchange = () => changeSaveLocation('clear_save_location');
$('save-place').onchange = () => changeSaveLocation('choose_save_location');
$('choose-location').onclick = () => changeSaveLocation('choose_save_location');
listen('open-settings', openSettings);
for (const choice of document.querySelectorAll('input[name="decoding"]')) choice.onchange = () => changeDecoding(choice.value);
$('open-options').onclick = openOptions;
$('options').addEventListener('input', syncOptions);
$('convert').onclick = convert;
$('cancel').onclick = () => invoke('cancel');
$('show').onclick = () => invoke('reveal', { path: state.result.videos[0].path });

listen('scan-progress', event => {
  state.readingCount = event.payload;
  if (state.reading) render();
});
listen('tauri://drag-enter', () => { $('drop-hint').hidden = Boolean(state.job); });
listen('tauri://drag-leave', () => { $('drop-hint').hidden = true; });
listen('tauri://drag-drop', event => {
  $('drop-hint').hidden = true;
  addInputs(event.payload.paths || []);
});

render();
invoke('start').then(async start => {
  if (start.os) document.documentElement.dataset.os = start.os;
  if (start.scheme) document.documentElement.dataset.scheme = start.scheme;
  // The saved choice of decoding applies before anything is opened.
  await Viewer.setDecoding(start.decoding || (await invoke('settings')).decoding);
  if (start.inputs.length) await addInputs(start.inputs);
  if (start.convert && state.scan) await convert();
  if (start.show === 'options' && state.scan) openOptions();
  if (start.show === 'view' && state.scan) {
    setTab('view');
    // Jump while paused, then play for a few seconds; after each, save pictures and say
    // how the cameras are doing.
    const check = async name => {
      const saved = await savePictures();
      invoke('page_error', { message: `viewer check (${name}): ${JSON.stringify({ ...Viewer.state, saved, tiles: Viewer.report() })}` });
    };
    const wait = ms => new Promise(done => setTimeout(done, ms));
    if (start.at) {
      Viewer.seek(Viewer.state.startMs + start.at * 1000);
      await wait(1500);
      await check('paused');
    }
    Viewer.play();
    await wait(5000);
    await check('playing');
    // Mark three seconds and save them as a clip.
    Viewer.pause();
    state.clips.ranges = [{ start: Viewer.state.nowMs - 3200, end: Viewer.state.nowMs - 200 }];
    await saveClip();
    const settings = await invoke('settings');
    invoke('page_error', { message: `clip check: ${$('saved-text').textContent}; out: ${JSON.stringify(state.out)}; settings: ${JSON.stringify(settings)}` });
    // Two clips, one selected (so its handles show), saved as one video per camera.
    const now = Viewer.state.nowMs;
    state.clips = { ...newClips(), ranges: [{ start: now - 4000, end: now - 3000 }, { start: now - 2000, end: now - 1000 }], join: true };
    selectClip(1);
    const handles = document.querySelectorAll('.clip-handle').length;
    const bands = document.querySelectorAll('.clip-band').length;
    await saveClip();
    invoke('page_error', { message: `joined clip check: ${$('saved-text').textContent}; bands ${bands}, handles ${handles}, button "${$('save-clip').textContent}"` });
    // Back on Convert, each camera's row should still have its thumbnail.
    setTab('convert');
    await wait(300);
    const drawn = document.querySelectorAll('.thumb canvas').length;
    invoke('page_error', { message: `thumbnail check: ${drawn} of ${state.scan.cameras.length} drawn` });
  }
});
