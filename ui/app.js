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
  inputs: [],
  reading: false,
  readingCount: null,   // [done, total] while reading
  scan: null,           // what the recordings hold
  scanError: null,
  outDir: null,         // chosen folder; null means the default
  options: { join: true, split: false, splitGb: 1, range: false, start: '', end: '' },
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
const validTime = text => /^\d{4}-\d{2}-\d{2}[ T]\d{2}:\d{2}(:\d{2})?Z?$/.test(text.trim());

function rangeProblem() {
  const { range, start, end } = state.options;
  if (!range) return null;
  for (const [name, text] of [['From', start], ['To', end]]) {
    if (text.trim() && !validTime(text)) return `${name}: write the time like 2026-01-02 03:04:05.`;
  }
  if (start.trim() && end.trim() && end.trim() <= start.trim()) return 'The end must be after the start.';
  return null;
}

// How many videos the current choices will make.
function videoCount() {
  if (!state.scan) return 0;
  return state.options.join ? state.scan.cameras.length : state.scan.cameras.reduce((n, c) => n + c.files, 0);
}

// Reading recordings

async function addInputs(paths) {
  const fresh = paths.filter(p => !state.inputs.includes(p));
  if (!fresh.length || state.job) return;
  state.inputs.push(...fresh);
  await read();
}

async function read() {
  Object.assign(state, { reading: true, readingCount: null, scanError: null, result: null, failure: null, log: [] });
  render();
  try {
    state.scan = await invoke('scan_recordings', { inputs: state.inputs });
    if (!state.options.start) state.options.start = state.scan.first;
    if (!state.options.end) state.options.end = state.scan.last;
  } catch (problem) {
    state.scan = null;
    state.scanError = String(problem);
    state.inputs = [];
  }
  state.reading = false;
  render();
  if (state.scan) drawThumbnails();
}

function clear() {
  Object.assign(state, { inputs: [], scan: null, scanError: null, outDir: null, result: null, failure: null, log: [] });
  state.options.start = state.options.end = '';
  render();
}

// Each camera's first picture, decoded by the web view itself.
async function drawThumbnails() {
  if (typeof VideoDecoder === 'undefined') return;
  for (const [index, camera] of state.scan.cameras.entries()) {
    const holder = document.querySelector(`[data-thumb="${index}"]`);
    if (!holder || !camera.codec) continue;
    try {
      const data = await invoke('keyframe', { camera: index });
      if (!data.byteLength) continue;
      const picture = await new Promise((resolve, reject) => {
        const decoder = new VideoDecoder({ output: resolve, error: reject });
        decoder.configure({ codec: camera.codec, optimizeForLatency: true });
        decoder.decode(new EncodedVideoChunk({ type: 'key', timestamp: 0, data }));
        decoder.flush().catch(reject);
      });
      const canvas = document.createElement('canvas');
      canvas.width = 224;
      canvas.height = 126;
      // Fill the thumbnail, cropping whatever does not fit its shape.
      const scale = Math.max(canvas.width / picture.displayWidth, canvas.height / picture.displayHeight);
      const [w, h] = [picture.displayWidth * scale, picture.displayHeight * scale];
      canvas.getContext('2d').drawImage(picture, (canvas.width - w) / 2, (canvas.height - h) / 2, w, h);
      picture.close();
      holder.replaceChildren(canvas);
    } catch (problem) {
      invoke('page_error', { message: `thumbnail for ${camera.label}: ${problem}` });
    }
  }
}

// Converting

async function convert() {
  if (state.job || !state.scan || rangeProblem()) return;
  Object.assign(state, { job: { done: 0, total: state.scan.recordings }, result: null, failure: null, log: [] });
  render();
  const events = new Channel();
  events.onmessage = event => {
    if (event.kind === 'log') state.log.push(event.line);
    if (event.kind === 'progress') state.job = { done: event.done, total: event.total };
    renderFooter();
  };
  const { join, split, splitGb, range, start, end } = state.options;
  try {
    state.result = await invoke('convert_recordings', {
      request: {
        inputs: state.inputs,
        outDir: state.outDir,
        join,
        splitGb: split ? Number(splitGb) : null,
        start: range ? start : null,
        end: range ? end : null,
      },
      onEvent: events,
    });
  } catch (problem) {
    state.failure = String(problem);
  }
  state.job = null;
  render();
  drawThumbnails();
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
  const text = el('div', 'camera-text');
  text.append(el('div', 'camera-name', camera.label));
  text.append(el('div', 'camera-when', `${plural(camera.files, 'recording', 'recordings')}, ${clock(camera.first)} to ${clock(camera.last)}`));

  const videos = state.result ? state.result.videos.filter(v => v.camera === camera.label) : [];
  if (videos.length) {
    const line = el('div', 'camera-state saved');
    const name = videos.length === 1 ? videos[0].fileName : `${videos.length} videos`;
    line.append(el('span', 'tick', '✓'), el('span', 'file', `Saved as ${name}`));
    const show = el('button', 'link', `Show in ${fileBrowser}`);
    show.onclick = () => invoke('reveal', { path: videos[0].path });
    line.append(show);
    text.append(line);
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
  $('footer').hidden = !scan;
  if (!scan) return;

  $('out-dir-name').textContent = folderName(state.outDir || scan.defaultOutDir);
  $('out-dir').title = state.outDir || scan.defaultOutDir;
  for (const id of ['out-dir', 'open-options']) $(id).disabled = Boolean(job);

  const notes = [];
  if (!state.options.join) notes.push('one video per file');
  if (state.options.split) notes.push(`split at ${state.options.splitGb} GB`);
  if (state.options.range) notes.push('part of the recording');
  $('options-note').textContent = notes.join(', ');

  $('progress').hidden = !job;
  if (job) {
    $('progress-fill').style.width = `${job.total ? (100 * job.done) / job.total : 0}%`;
    $('progress-text').textContent = `${job.done} of ${plural(job.total, 'recording', 'recordings')}`;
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
  $('convert').disabled = !scan.cameras.length || Boolean(rangeProblem());
}

function render() {
  const { scan, reading } = state;
  $('empty').hidden = reading || Boolean(scan);
  $('reading').hidden = !reading;
  $('list').hidden = reading || !scan;
  for (const id of ['add-folder', 'add-files']) $(id).disabled = reading || Boolean(state.job);

  if (reading) {
    $('reading-count').textContent = state.readingCount
      ? `${state.readingCount[0]} of ${plural(state.readingCount[1], 'recording', 'recordings')}`
      : 'Looking for cameras';
  }
  const emptyText = $('empty').querySelector('p');
  emptyText.textContent = state.scanError
    ? `That could not be used: ${state.scanError}.`
    : 'Drop a folder of .mcap recordings, or single files. Each camera becomes one video.';

  if (scan) {
    $('headline').textContent = scan.cameras.length ? plural(scan.cameras.length, 'camera', 'cameras') : 'No camera video found';
    $('subline').textContent = scan.cameras.length
      ? `${plural(scan.recordings, 'recording', 'recordings')}. ${when(scan.first, scan.last)} UTC`
      : `${plural(scan.recordings, 'recording was', 'recordings were')} read.`;
    $('clear').disabled = Boolean(state.job);
    $('cameras').replaceChildren(...scan.cameras.map(renderCamera));
    $('cameras').hidden = !scan.cameras.length;

    const problems = [...scan.problems, ...(state.result ? state.result.problems : [])];
    $('problems').hidden = !problems.length;
    $('problems-title').textContent = plural(problems.length, 'problem', 'problems');
    $('problem-list').replaceChildren(...[...new Set(problems)].map(p => el('li', '', p)));

    $('details').hidden = !state.log.length;
    $('log').textContent = state.log.join('\n');
  }
  renderFooter();
}

// Choosing files and folders

async function choose(directory) {
  const picked = await invoke('plugin:dialog|open', {
    options: {
      directory,
      multiple: true,
      title: directory ? 'Choose folders of recordings' : 'Choose recordings',
      filters: directory ? [] : [{ name: 'Recordings', extensions: ['mcap'] }],
    },
  });
  if (picked) addInputs([].concat(picked).map(p => (typeof p === 'string' ? p : p.path)));
}

async function chooseOutDir() {
  const picked = await invoke('plugin:dialog|open', { options: { directory: true, multiple: false, title: 'Save videos to' } });
  if (picked) {
    state.outDir = typeof picked === 'string' ? picked : picked.path;
    renderFooter();
  }
}

// Options

function openOptions() {
  const o = state.options;
  $('join').checked = o.join;
  $('split').checked = o.split;
  $('split-gb').value = o.splitGb;
  $('range').checked = o.range;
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
  });
  $('range-fields').hidden = !state.options.range;
  const problem = rangeProblem();
  $('range-problem').hidden = !problem;
  $('range-problem').textContent = problem || '';
  // New choices mean the last result no longer describes what Convert will do.
  state.result = null;
  state.failure = null;
  render();
  if (state.scan) drawThumbnails();
}

async function openAbout() {
  const about = await invoke('about');
  $('about-version').textContent = `Version ${about.version}`;
  $('about-ffmpeg').textContent = `This software uses libraries from the FFmpeg project (ffmpeg.org) under the ${about.ffmpegLicense}.`;
  $('about-ffmpeg-build').textContent = `FFmpeg build ${about.ffmpegBuild}. Its source code is available from ffmpeg.org.`;
  $('about-license').textContent = about.ffmpegLicenseText;
  $('about-sheet').showModal();
}

// Wiring

$('add-folder').onclick = $('choose-folder').onclick = () => choose(true);
$('add-files').onclick = $('choose-files').onclick = () => choose(false);
$('clear').onclick = clear;
$('stop-reading').onclick = () => invoke('cancel');
$('out-dir').onclick = chooseOutDir;
$('open-options').onclick = openOptions;
$('options').addEventListener('input', syncOptions);
$('about').onclick = openAbout;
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
  if (start.inputs.length) await addInputs(start.inputs);
  if (start.convert && state.scan) await convert();
  if (start.show === 'options' && state.scan) openOptions();
  if (start.show === 'about') openAbout();
});
