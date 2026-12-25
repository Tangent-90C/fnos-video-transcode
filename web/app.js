import { TrimApp } from "./trim-app.js";

const appName = "video-transcode";
const base = "/app/" + appName;
const $ = (id) => document.getElementById(id);
const form = $("options");
const fields = form.elements;
const composer = $("composer");
const reencode = $("force-reencode");
const deleteSource = $("delete-source");
const deleteSourceAfterRecovery = $("delete-source-after-recovery");
const includeSubfolders = $("include-subfolders");
const emptySelection = $("selection").firstElementChild.cloneNode(true);
const audioNames = {copy: "保留原音轨", aac: "AAC", opus: "Opus", flac: "FLAC"};
const engineNames = {bundled: "内置 FFmpeg", system: "NAS FFmpeg"};
const hardwareNames = {vaapi: "VAAPI", qsv: "Intel QSV"};
const statusNames = {waiting: "等待中", running: "转码中", paused: "已暂停", done: "完成", skipped: "已跳过 · 本应用已压缩", failed: "失败", canceled: "已取消"};
const pickerGroups = ["myFiles", "team", "external", "remote", "otherShare", "favorites"];
const sdk = new TrimApp({appName});
const authKey = appName + ":pending-auth";

let config;
let files = [];
let ungrantedFolders = [];
const folders = new Map();
const excludedFiles = new Set();
let preview = [];
let exportPath = "";
let busy = false;
let outputReady = false;
let queueRequest = 0;
let queueReceived = 0;
let queueEtag;
const jobRows = new Map();
let queueFilter = "all";
let queueJobs = [];
let queuePaused = false;
let bulkBusy = false;
let queueNoticeTimer;
let hostConnected;
sdk.ready().then(
  () => { hostConnected = !sdk.isStandaloneWeb; },
  () => { hostConnected = false; },
).finally(availableControls);

function parseReply(text, status = 200) {
  let data;
  try {
    data = JSON.parse(text);
  } catch {
    // The fnOS gateway can return plain text instead of the application's JSON.
  }
  const message = data?.error ?? data?.message ?? (typeof data === "string" ? data : text);
  if (status === 401 || (typeof message === "string" && message.trim().toLowerCase() === "invalid token")) {
    throw new Error("飞牛登录状态已失效，请从飞牛桌面重新打开应用");
  }
  if (data?.error) throw new Error(data.error);
  if (status === 403) throw new Error("访问被拒绝，请检查当前账号的权限");
  if (status >= 400) throw new Error(`请求失败（HTTP ${status}）`);
  if (!data || typeof data !== "object") throw new Error("服务返回了无法识别的数据");
  return data;
}

async function api(path, data, signal) {
  const request = data === undefined ? {signal: AbortSignal.timeout(15000)} : {
    method: "POST",
    headers: {"Content-Type": "application/json", "X-Transcode-Request": "1"},
    body: JSON.stringify(data),
    signal,
  };
  if (path === "scan") request.headers.Accept = "application/x-ndjson";
  const result = await fetch(base + "/api/" + path, request);
  if (result.status === 204 && data !== undefined) return;
  const type = result.headers.get("content-type") || "";
  if (path === "thumbnail" && result.ok && type.startsWith("image/")) return result.blob();
  if (path === "scan" && result.ok && type.startsWith("application/x-ndjson")) return readScan(result.body, data.mode);
  return parseReply(await result.text(), result.status);
}

function notice(message, failed = false, inQueue = false) {
  const node = $(composer.open && !inQueue ? "draft-notice" : "notice");
  node.hidden = !message;
  node.textContent = message;
  node.classList.toggle("error", failed);
  node.setAttribute("role", failed ? "alert" : "status");
}

function queueNotice(count, marked = 0, unverified = 0) {
  if (count && queueFilter !== "all") document.querySelector('[data-filter="all"]').click();
  const node = $("queue-notice");
  clearTimeout(queueNoticeTimer);
  node.classList.remove("fading");
  node.textContent = [count ? "已加入 " + count + " 个任务" : "", ...filterMessages(marked, unverified)].filter(Boolean).join(" · ");
  queueNoticeTimer = setTimeout(() => {
    node.classList.add("fading");
    queueNoticeTimer = setTimeout(() => { node.textContent = ""; }, 250);
  }, 3600);
}

function filterMessages(marked, unverified) {
  const messages = [];
  if (marked) messages.push("已排除 " + marked + " 个本应用转码过的视频");
  if (unverified) messages.push(unverified + " 个视频暂未确认是否已压缩，将在转码前复查");
  return messages;
}

function readAuthReturn() {
  const params = new URLSearchParams(location.search);
  if (!params.has("state") && !params.has("method") && !params.has("status")) return null;
  history.replaceState(null, "", base + "/");
  try {
    const raw = sessionStorage.getItem(authKey);
    sessionStorage.removeItem(authKey);
    const pending = JSON.parse(raw);
    if (!pending || Date.now() - pending.started > 30 * 60 * 1000) return null;
    const result = sdk.parseAppAuthCallback(params);
    if (pending.state !== result.state || result.appName !== appName ||
        result.method !== (pending.method ?? "pickUserFile")) return null;
    return {pending, result};
  } catch {
    return null;
  }
}

async function requestAuthorization(method, options, pickerContext) {
  if (hostConnected) {
    try {
      const result = method === "authorizeUserFile"
        ? await sdk.authorizeUserFile(options.path)
        : await sdk.pickUserFile(options);
      return selectedPaths(result);
    } catch (error) {
      if (!(error instanceof TypeError) && error.code !== "ConnectionDestroyed") throw error;
    }
  }

  const state = Array.from(crypto.getRandomValues(new Uint32Array(4))).join("-");
  const url = new URL(await sdk.buildAppAuthUrl(method, {
    ...options, appName, state, redirectUri: base + "/auth-return.html",
  }));
  if (url.origin !== location.origin) throw new Error("请通过飞牛统一网关打开应用");
  if (options.multiple) url.searchParams.set("multiple", "true");
  sessionStorage.setItem(authKey, JSON.stringify({
    state, method, uid: config.uid, started: Date.now(), pickerContext,
    settings: Object.fromEntries(new FormData(form)),
    files, folders: [...folders], excludedFiles: [...excludedFiles], exportPath,
    forceReencode: reencode.checked, deleteSource: deleteSource.checked,
    deleteSourceAfterRecovery: deleteSourceAfterRecovery.checked,
    includeSubfolders: includeSubfolders.checked,
    moreSettings: $("more-settings").open,
  }));
  location.assign(url.href);
  return null;
}

function selectedPaths(result) {
  if (result == null) return null;
  if (result.code && result.code !== "0") {
    if (/cancel|取消/i.test(result.msg || "")) return null;
    throw new Error(result.msg || "文件授权失败");
  }
  if (result.data === false) return null;
  const data = typeof result === "string" || Array.isArray(result) ? result : result.data ?? result.paths;
  const paths = typeof data === "string" ? [data] : data;
  return Array.isArray(paths) ? paths.filter((path) => typeof path === "string" && path.startsWith("/"))
    .map((path) => path.replace(/\/+$/, "")).filter(Boolean) : [];
}

function nameOf(path) {
  return path.slice(path.lastIndexOf("/") + 1);
}

function directoryOf(path) {
  return path.slice(0, path.lastIndexOf("/")) || "/";
}

function appendText(parent, tag, content, className) {
  const node = document.createElement(tag);
  node.textContent = content;
  if (className) node.className = className;
  parent.append(node);
  return node;
}

function addPager(list, label, redraw) {
  const pageSize = 100;
  const controls = document.createElement("nav");
  controls.className = "pager";
  controls.setAttribute("aria-label", label);
  controls.hidden = true;
  list.before(controls);
  const previous = appendText(controls, "button", "上一页", "quiet");
  const status = appendText(controls, "span", "", "muted");
  const next = appendText(controls, "button", "下一页", "quiet");
  status.setAttribute("aria-live", "polite");
  const pager = {
    controls,
    page: 0,
    visible(items) {
      const total = Math.max(1, Math.ceil(items.length / pageSize));
      this.page = Math.min(this.page, total - 1);
      controls.hidden = total === 1;
      previous.disabled = this.page === 0;
      next.disabled = this.page === total - 1;
      const message = (this.page + 1) + " / " + total;
      if (status.textContent !== message) status.textContent = message;
      return items.slice(this.page * pageSize, (this.page + 1) * pageSize);
    },
  };
  for (const [button, step, other] of [[previous, -1, next], [next, 1, previous]]) {
    button.type = "button";
    button.addEventListener("click", () => {
      pager.page += step;
      redraw();
      list.scrollTop = 0;
      if (button.disabled) other.focus({preventScroll: true});
    });
  }
  return pager;
}

const selectionPager = addPager($("selection"), "素材分页", renderSelection);
const pendingPager = addPager($("pending-jobs"), "未完成或有异常任务分页", renderJobs);
const completedPager = addPager($("completed-jobs"), "正常完成任务分页", renderJobs);

function availableControls() {
  const ready = Boolean(config) && !busy;
  const pickerReady = ready && !config.local && hostConnected !== undefined;
  form.inert = busy;
  $("new-job").disabled = !config;
  $("engine-choice").disabled = !ready;
  $("files").disabled = !pickerReady;
  $("folder").disabled = !pickerReady;
  includeSubfolders.disabled = !pickerReady;
  $("local-selection-note").hidden = !config?.local;
  const grantSelected = $("grant-selected");
  grantSelected.hidden = !ungrantedFolders.length;
  grantSelected.disabled = !pickerReady;
  $("clear-sources").disabled = !ready || files.length + folders.size === 0;
  $("destination").disabled = !pickerReady;
  $("output-other").disabled = !pickerReady;
  const submit = $("submit");
  submit.textContent = preview.length ? "加入队列（" + preview.length + " 个文件）" : "加入队列";
  submit.disabled = !ready || !config.engines[config.engine]?.ready || !preview.length || !outputReady;
  $("selection").inert = busy;
  selectionPager.controls.inert = busy;
  $("jobs").classList.toggle("host-connected", Boolean(hostConnected));
}

let thumbnailBatch;
let loadingThumbnail = false;
const thumbnailUrls = new Set();
const visibleThumbnails = new Set();
const thumbnailObserver = new IntersectionObserver((entries) => {
  for (const {target, isIntersecting} of entries) {
    if (isIntersecting && target.isConnected) visibleThumbnails.add(target);
    else visibleThumbnails.delete(target);
  }
  loadThumbnails();
});

async function loadThumbnails() {
  if (loadingThumbnail) return;
  loadingThumbnail = true;
  try {
    for (const image of visibleThumbnails) {
      visibleThumbnails.delete(image);
      thumbnailObserver.unobserve(image);
      if (!image.isConnected) continue;
      const signal = thumbnailBatch.signal;
      try {
        const blob = await api("thumbnail", {path: image.dataset.path}, signal);
        if (!blob || signal.aborted || !image.isConnected) continue;
        const url = URL.createObjectURL(blob);
        thumbnailUrls.add(url);
        try {
          image.src = url;
          await image.decode();
        } catch {
          image.removeAttribute("src");
        }
      } catch {
        // Keep the placeholder when the file cannot be previewed.
      }
    }
  } finally {
    loadingThumbnail = false;
  }
}

function updateSelectionCount() {
  $("count").textContent = preview.length ? preview.length + " 个文件" : "";
  availableControls();
}

function renderSelection() {
  for (const url of thumbnailUrls) URL.revokeObjectURL(url);
  thumbnailUrls.clear();
  thumbnailBatch?.abort();
  thumbnailBatch = new AbortController();
  thumbnailObserver.disconnect();
  visibleThumbnails.clear();
  const area = $("selection");
  const visible = selectionPager.visible(preview);
  if (!preview.length) {
    area.replaceChildren(emptySelection.cloneNode(true));
    if (ungrantedFolders.length) {
      area.querySelector("strong").textContent = "所选素材正在等待目录授权";
      area.querySelector(".empty span").textContent = "授权后，应用会重新扫描所选素材";
    } else if (files.length + folders.size) {
      area.querySelector("strong").textContent = "本批没有可转码的文件";
      area.querySelector(".empty span").textContent = "可添加素材或调整扫描范围";
    }
  } else {
    const fragment = document.createDocumentFragment();
    for (const path of visible) {
      const item = document.createElement("div");
      item.className = "file";
      const visual = appendText(item, "div", "", "file-visual");
      const image = document.createElement("img");
      image.alt = "";
      image.dataset.path = path;
      visual.append(image);
      if (fields.mode.value === "video") thumbnailObserver.observe(image);
      const label = appendText(item, "div", "", "file-label");
      appendText(label, "div", nameOf(path));
      appendText(label, "span", path, "muted");
      const remove = appendText(item, "button", "移除", "quiet");
      remove.type = "button";
      remove.setAttribute("aria-label", "从本批移除 " + nameOf(path));
      remove.addEventListener("click", async () => {
        if (busy) return;
        const index = [...area.children].indexOf(item);
        await withBusy(async () => {
          excludedFiles.add(path);
          files = files.filter((file) => file !== path);
          preview = preview.filter((file) => file !== path);
          const url = image.getAttribute("src");
          if (thumbnailUrls.delete(url)) URL.revokeObjectURL(url);
          thumbnailObserver.unobserve(image);
          visibleThumbnails.delete(image);
          item.remove();
          if (!preview.length || !selectionPager.controls.hidden) renderSelection();
          else updateSelectionCount();
          await checkOutput();
        });
        const neighbor = area.children[index] || area.children[index - 1];
        (neighbor?.querySelector("button") || $("files")).focus({preventScroll: true});
      });
      fragment.append(item);
    }
    area.replaceChildren(fragment);
  }
  updateSelectionCount();
}

function updateOptions() {
  const audioOnly = fields.mode.value === "audio";
  $("video-fields").hidden = audioOnly;
  $("more-settings").hidden = audioOnly;
  $("delete-source-options").hidden = !deleteSource.checked;
  if (!deleteSource.checked) deleteSourceAfterRecovery.checked = false;
  $("audio-only").hidden = !audioOnly;
  $("hardware-field").hidden = audioOnly;
  const engine = config?.engines[config.engine];
  const selectedMethod = fields.hardware.value;
  const methods = [new Option("软件编码", "software")];
  if (!audioOnly) {
    const hardwareCodecs = {vaapi: engine?.hardwareCodecs, qsv: engine?.qsvCodecs};
    for (const [method, codecs] of Object.entries(hardwareCodecs)) {
      if (codecs?.includes(fields.codec.value)) {
        methods.push(new Option(hardwareNames[method] + " 硬件编码", method));
      }
    }
  }
  fields.hardware.replaceChildren(...methods);
  if (methods.some((option) => option.value === selectedMethod)) fields.hardware.value = selectedMethod;
  $("quality-note").hidden = audioOnly || fields.quality.value !== "near-lossless";
  const mp4 = fields.container.querySelector('[value="mp4"]');
  mp4.disabled = fields.codec.value === "vp9";
  if (mp4.disabled && fields.container.value === "mp4") fields.container.value = "mkv";
  $("container-note").hidden = audioOnly || fields.container.value !== "source";
  const prior = fields.audio.value;
  const choices = fields.container.value === "mp4" ? ["copy", "aac"] : ["copy", "aac", "opus", "flac"];
  fields.audio.replaceChildren(...choices.map((choice) => new Option(audioNames[choice], choice)));
  fields.audio.value = choices.includes(prior) ? prior : choices[0];
  $("export").hidden = fields.destination.value !== "export";
  const cores = config?.cpuCount;
  const limits = {
    full: cores ? "使用全部 " + cores + " 个可用逻辑核心" : "使用全部可用核心",
    balanced: cores > 1 ? "最多使用 " + Math.floor(cores / 2) + " 个逻辑核心" : "单核 CPU 占用目标为 50%",
    background: "单核 CPU 占用目标为 25%，使用最低调度优先级",
  };
  $("cpu-note").textContent = limits[fields.cpu.value];
  availableControls();
}

let scanController;
$("cancel-scan").addEventListener("click", () => scanController?.abort());

function showProgress({found, recent, checked}, mode) {
  const bar = $("scan-progress");
  const count = `已找到 ${found} 个${mode === "video" ? "视频" : "媒体文件"}`;
  if (checked == null) {
    bar.removeAttribute("value");
    $("scan-status").textContent = "正在扫描 · " + count;
  } else {
    bar.max = found;
    bar.value = checked;
    $("scan-status").textContent = `${count} · 已检查转码标记 ${checked}/${found}`;
  }
  const list = $("scan-recent");
  list.replaceChildren();
  for (const path of recent) appendText(list, "div", nameOf(path)).title = path;
}

async function readScan(body, mode) {
  const reader = body.pipeThrough(new TextDecoderStream()).getReader();
  let pending = "";
  while (true) {
    const {done, value} = await reader.read();
    if (done && !pending) throw new Error("扫描连接已中断，请重试");
    const lines = (pending + (done ? "\n" : value)).split("\n");
    pending = lines.pop();
    for (const line of lines) {
      const update = parseReply(line);
      if (update.files) return update;
      showProgress(update, mode);
    }
  }
}

async function checkOutput() {
  const note = $("output-note");
  const actions = $("output-actions");
  outputReady = false;
  availableControls();
  const paths = fields.destination.value === "export" ? [exportPath].filter(Boolean) :
    [...new Set(preview.map(directoryOf))];
  note.textContent = "";
  note.hidden = true;
  actions.hidden = true;
  if (!paths.length) return;
  try {
    await api("output", {paths});
    outputReady = true;
  } catch (error) {
    note.textContent = error.message;
    note.hidden = false;
    actions.hidden = false;
  }
  availableControls();
}

async function scan(addedFolder, addedFiles = []) {
  const selectedFiles = addedFiles.length ? [...new Set([...files, ...addedFiles])] : files;
  const selectedFolders = addedFolder ? new Map(folders).set(addedFolder, includeSubfolders.checked) : folders;
  if (selectedFiles.length + selectedFolders.size === 0) {
    ungrantedFolders = [];
    preview = [];
    renderSelection();
    await checkOutput();
    return;
  }
  const mode = fields.mode.value;
  const forceReencode = mode === "video" && reencode.checked;
  const recursive_folders = [...selectedFolders].filter(([, recursive]) => recursive).map(([path]) => path);
  scanController = new AbortController();
  const {signal} = scanController;
  showProgress({found: 0, recent: []}, mode);
  $("scanning").hidden = false;
  let result;
  try {
    result = await api("scan", {
      files: selectedFiles, folders: [...selectedFolders.keys()], recursive_folders, mode, forceReencode,
    }, signal);
    signal.throwIfAborted();
  } finally {
    scanController = null;
    $("scanning").hidden = true;
  }
  selectionPager.page = 0;
  files = selectedFiles;
  for (const path of addedFiles) excludedFiles.delete(path);
  if (addedFolder) folders.set(addedFolder, selectedFolders.get(addedFolder));
  preview = result.files.filter((file) => !excludedFiles.has(file));
  ungrantedFolders = result.ungrantedFolders;
  renderSelection();
  const messages = filterMessages(result.alreadyTranscoded, result.unverified);
  if (result.shallowEmptyFolders?.includes(addedFolder)) {
    const media = mode === "video" ? "视频" : "媒体文件";
    messages.unshift(`「${nameOf(addedFolder)}」当前层没有找到${media}，请勾选「添加文件夹时包含子文件夹」后重新添加。`);
  }
  if (ungrantedFolders.length) messages.push("所选素材还有 " + ungrantedFolders.length + " 个目录待授权");
  if (result.skipped) messages.push("已跳过 " + result.skipped + " 个无法读取或格式不匹配的项目");
  notice(messages.join(" · "));
  await checkOutput();
}

async function withBusy(action) {
  if (busy) return;
  const focused = document.activeElement;
  busy = true;
  availableControls();
  notice("");
  try {
    await action();
  } catch (error) {
    if (error.name === "AbortError") {
      if (composer.open) notice("已取消扫描");
    } else if (!/cancel|取消/i.test(error.message)) notice(error.message, true);
  } finally {
    busy = false;
    availableControls();
    if (document.activeElement === document.body && focused instanceof HTMLElement) {
      if (focused.closest("[hidden]") || focused.disabled) $("files").focus({preventScroll: true});
      else focused.focus({preventScroll: true});
    }
  }
}

async function pickDirectory(kind, title, okText) {
  const paths = await requestAuthorization("pickUserFile", {
    directory: true, title, okText, sidebarGroup: pickerGroups,
  }, {kind});
  return paths?.[0];
}

$("files").addEventListener("click", () => withBusy(async () => {
  const extensions = fields.mode.value === "audio"
    ? [...config.videoExtensions, ...config.audioExtensions] : config.videoExtensions;
  const paths = await requestAuthorization("pickUserFile", {
    directory: false, multiple: true, accept: extensions.map((ext) => "." + ext),
    title: "选择媒体文件", sidebarGroup: pickerGroups,
  }, {kind: "media"});
  if (paths?.length) await scan(undefined, paths);
}));
$("folder").addEventListener("click", () => withBusy(async () => {
  const path = await pickDirectory("folder", "选择源文件夹", "添加文件夹");
  if (path) await scan(path);
}));
$("grant-selected").addEventListener("click", () => withBusy(async () => {
  let paths;
  try {
    paths = await requestAuthorization("authorizeUserFile", {
      path: ungrantedFolders[0],
    }, {kind: "media-directory"});
  } catch (error) {
    throw new Error("素材目录授权失败。也可从「添加文件夹」中授权目录。 " + error.message);
  }
  if (paths) await scan();
}));
$("clear-sources").addEventListener("click", () => withBusy(async () => {
  files = [];
  folders.clear();
  excludedFiles.clear();
  await scan();
}));
function setExport(path) {
  exportPath = path;
  $("destination-path").textContent = path;
  fields.destination.value = "export";
  updateOptions();
}

async function chooseExport() {
  const path = await pickDirectory("export", "选择导出目录", "确认导出目录");
  if (path) {
    setExport(path);
    await checkOutput();
  }
}
$("destination").addEventListener("click", () => withBusy(chooseExport));
$("output-recheck").addEventListener("click", () => withBusy(checkOutput));
$("output-other").addEventListener("click", () => withBusy(chooseExport));
form.addEventListener("change", (event) => {
  updateOptions();
  if (event.target.name === "destination") withBusy(checkOutput);
  if (event.target.name === "mode" || event.target === reencode) {
    if (busy) {
      notice("正在处理文件选择，请稍候");
      return;
    }
    withBusy(async () => {
      try {
        await scan();
      } catch (error) {
        if (event.target === reencode) reencode.checked = !reencode.checked;
        else fields.mode.value = fields.mode.value === "video" ? "audio" : "video";
        updateOptions();
        throw error;
      }
    });
  }
});
form.addEventListener("submit", (event) => {
  event.preventDefault();
  withBusy(async () => {
    const options = Object.fromEntries(new FormData(form));
    options.resolution = Number(options.resolution);
    if (options.mode === "video" && options.hardware !== "software") {
      options.hardwareMethod = options.hardware;
    }
    delete options.hardware;
    if (options.mode === "audio") options.audio = options.audioFormat;
    if (options.mode === "video" && deleteSource.checked) {
      options.deleteSource = true;
      if (deleteSourceAfterRecovery.checked) options.deleteSourceAfterRecovery = true;
    }
    delete options.audioFormat;
    options.output = options.destination === "export" ? exportPath : "";
    delete options.destination;
    let result;
    try {
      notice("正在加入队列…");
      const forceReencode = options.mode === "video" && reencode.checked;
      result = await api("jobs", {inputs: preview, settings: options, forceReencode});
    } catch (error) {
      await checkOutput();
      throw error;
    }
    if (!result.added) {
      await scan();
      if (result.alreadyTranscoded && preview.length) {
        notice(filterMessages(result.alreadyTranscoded, result.unverified).join(" · "));
      }
      return;
    }
    reencode.checked = false;
    files = [];
    folders.clear();
    excludedFiles.clear();
    ungrantedFolders = [];
    preview = [];
    renderSelection();
    outputReady = false;
    composer.close();
    queueNotice(result.added, result.alreadyTranscoded, result.unverified);
    await updateJobs();
    $("queue-title").scrollIntoView({block: "nearest"});
  });
});

function openComposer() {
  composer.showModal();
  $("files").focus();
}

$("new-job").addEventListener("click", openComposer);
$("close-composer").addEventListener("click", () => composer.close());
composer.addEventListener("close", () => {
  scanController?.abort();
  deleteSource.checked = false;
  deleteSourceAfterRecovery.checked = false;
  $("delete-source-options").hidden = true;
  $("new-job").focus({preventScroll: true});
});

async function restoreAuthorization(returned) {
  if (!returned || returned.pending.uid !== config.uid) return;
  const {pending, result} = returned;
  const {settings, pickerContext} = pending;
  for (const [name, value] of Object.entries(settings)) {
    if (fields[name]) fields[name].value = value;
  }
  files = pending.files;
  for (const [path, recursive] of pending.folders) folders.set(path, recursive);
  for (const path of pending.excludedFiles) excludedFiles.add(path);
  exportPath = pending.exportPath;
  $("destination-path").textContent = exportPath;
  reencode.checked = pending.forceReencode;
  deleteSource.checked = !!pending.deleteSource;
  deleteSourceAfterRecovery.checked = !!pending.deleteSourceAfterRecovery;
  includeSubfolders.checked = Boolean(pending.includeSubfolders ?? pickerContext.recursive);
  $("more-settings").open = pending.moreSettings;
  updateOptions();
  if (settings.audio) fields.audio.value = settings.audio;
  openComposer();
  const granted = result.status === "success" ? selectedPaths(result.path ?? []) : [];
  await withBusy(async () => {
    if (pickerContext.kind === "export" && granted.length) setExport(granted[0]);
    const addedFolder = pickerContext.kind === "folder" ? granted[0] : undefined;
    try {
      await scan(addedFolder, pickerContext.kind === "media" ? granted : []);
    } catch (error) {
      if (addedFolder && error.name !== "AbortError") await scan();
      throw error;
    }
    if (result.status !== "success" && result.status !== "cancel") notice("飞牛未授予访问权限", true);
  });
}

function jobAction(id, action) {
  return async (event) => {
    const button = event.currentTarget;
    button.disabled = true;
    try {
      await api(id ? "jobs/" + id + "/" + action : "jobs/" + action, {});
      await updateJobs();
      if (action === "reencode") queueNotice(1);
    } catch (error) {
      notice(error.message, true, true);
    } finally {
      if (action === "clear" || action === "clear-abnormal") renderJobs();
      else button.disabled = false;
    }
  };
}

function connectionNotice(error) {
  const node = $("connection-notice");
  node.hidden = !error;
  if (!error) return;
  const reason = error instanceof TypeError || error.name === "TimeoutError" ? "暂时无法连接转码服务" : error.message;
  const message = reason + "。正在自动重试" + (queueJobs.length ? "，当前进度可能不是最新的。" : "。");
  if (node.textContent !== message) node.textContent = message;
}

async function updateJobs() {
  const request = ++queueRequest;
  let response, jobs;
  try {
    response = await fetch(base + "/api/jobs", {
      cache: "no-store",
      signal: AbortSignal.timeout(15000),
      headers: queueEtag ? {"If-None-Match": queueEtag} : {},
    });
    if (response.status !== 304) {
      jobs = parseReply(await response.text(), response.status);
      if (!Array.isArray(jobs) || jobs.some(job => !job?.id || !job.input || !job.settings)) {
        throw new Error("队列数据格式异常");
      }
    }
  } catch (error) {
    if (request < queueReceived) return;
    queueReceived = request;
    connectionNotice(error);
    return;
  }
  if (request < queueReceived) return;
  queueReceived = request;
  connectionNotice();
  if (response.status === 304) return;
  queueEtag = response.headers.get("ETag");
  queuePaused = response.headers.get("X-Queue-Paused") === "1";
  queueJobs = jobs;
  renderJobs();
}

function formatTime(seconds) {
  const minutes = Math.floor(seconds / 60);
  if (minutes >= 60) return Math.floor(minutes / 60) + " 小时 " + minutes % 60 + " 分";
  if (minutes) return minutes + " 分 " + seconds % 60 + " 秒";
  return seconds + " 秒";
}

function formatBytes(bytes) {
  const units = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
  const unit = bytes > 0 ? Math.min(Math.floor(Math.log2(bytes) / 10), units.length - 1) : 0;
  const value = bytes / 1024 ** unit;
  return value.toLocaleString("zh-CN", {maximumFractionDigits: unit ? 1 : 0}) + " " + units[unit];
}

function formatSizes(job) {
  if (job.inputBytes == null) return job.outputBytes == null ? "" : formatBytes(job.outputBytes);
  if (job.outputBytes == null) return formatBytes(job.inputBytes);
  const sizes = formatBytes(job.inputBytes) + " → " + formatBytes(job.outputBytes);
  if (!job.inputBytes || job.inputBytes === job.outputBytes) return sizes;
  const percent = Math.abs(100 * (1 - job.outputBytes / job.inputBytes));
  const change = percent < 1 ? "不到 1%" : Math.round(percent) + "%";
  return sizes + " · " + (job.outputBytes < job.inputBytes ? "节省 " : "增大 ") + change;
}

async function copyText(text) {
  if (navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // A gateway iframe may block the Clipboard API.
    }
  }
  const focused = document.activeElement;
  const field = document.createElement("textarea");
  field.className = "sr-only";
  field.value = text;
  field.readOnly = true;
  document.body.append(field);
  try {
    field.select();
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    field.remove();
    focused?.focus({preventScroll: true});
  }
}

function addPath(details, label) {
  const line = appendText(details, "div", "", "job-path");
  appendText(line, "span", label, "muted");
  const path = appendText(line, "code", "", "path");
  const copy = appendText(line, "button", "复制", "quiet");
  copy.type = "button";
  copy.setAttribute("aria-label", "复制" + label + "路径");
  copy.addEventListener("click", async () => {
    if (await copyText(path.textContent)) {
      copy.textContent = "已复制";
      setTimeout(() => { copy.textContent = "复制"; }, 1500);
    } else {
      notice("无法写入剪贴板，请选中路径手动复制。", true);
    }
  });
  return {line, path};
}

function createJobRow(job) {
  const row = document.createElement("article");
  row.className = "job";
  const description = appendText(row, "div", "");
  const name = appendText(description, "strong", "");
  const summary = appendText(description, "p", "");
  const error = appendText(description, "p", "", "job-error");
  const details = appendText(description, "details", "", "job-details");
  appendText(details, "summary", "任务详情");
  const input = addPath(details, "源文件");
  const output = addPath(details, "输出文件");
  const controls = appendText(row, "div", "", "actions");
  const status = appendText(controls, "span", "", "status");
  const buttons = {};
  const detailsActions = appendText(details, "div", "", "actions details-actions");
  for (const [action, label] of [["pause", "暂停"], ["resume", "继续"], ["cancel", "取消"], ["retry", "重试"], ["reencode", "仍然转码"], ["delete", "删除记录"]]) {
    const button = appendText(action === "delete" ? detailsActions : controls, "button", label, "quiet");
    button.type = "button";
    button.addEventListener("click", jobAction(job.id, action));
    buttons[action] = button;
  }
  const openDirectory = appendText(detailsActions, "button", "打开所在目录", "quiet open-directory");
  openDirectory.type = "button";
  openDirectory.addEventListener("click", async () => {
    try {
      const opened = await sdk.openFileManager(directoryOf(output.path.textContent));
      if (opened === false) notice("无法打开飞牛文件管理器", true);
    } catch (error) {
      notice(error.message || "无法打开飞牛文件管理器", true);
    }
  });
  const progress = document.createElement("progress");
  progress.setAttribute("aria-label", "转码进度");
  progress.max = 100;
  row.append(progress);
  return {row, name, summary, input, output, error, status, buttons, openDirectory, progress};
}

function updateJobRow(item, job) {
  const options = job.settings;
  const output = job.result || job.input;
  const extension = nameOf(output).split(".").at(-1).toUpperCase();
  const container = options.container === "source" ? (job.result ? extension : "随原视频格式") : options.container.toUpperCase();
  const format = options.mode === "audio" ? audioNames[options.audio] : container + " · " + options.codec.toUpperCase();
  item.name.textContent = nameOf(output);
  const summary = [];
  if (job.status !== "skipped") {
    summary.push(format);
    const method = options.hardwareMethod || (options.hardware ? "vaapi" : "");
    if (hardwareNames[method]) summary.push(hardwareNames[method] + " 硬件编码");
  }
  const encoding = job.status === "running" || job.status === "paused";
  const verifying = job.status === "running" && Boolean(job.verifying);
  if (encoding) {
    if (!verifying && job.status === "running" && job.speed > 0) summary.push(job.speed.toFixed(2) + "×");
    if (!verifying && job.status === "running" && job.etaSeconds != null) summary.push("预计还需 " + formatTime(job.etaSeconds));
    if (job.writtenBytes != null) summary.push("已生成 " + formatBytes(job.writtenBytes));
  }
  if (job.status === "done") summary.push(formatSizes(job));
  if (job.sourceDeleted) summary.push("已删除原片");
  if (options.deleteSource && (job.status === "waiting" || encoding)) summary.push("完成后删除原片");
  item.summary.textContent = summary.filter(Boolean).join(" · ");
  item.summary.hidden = !item.summary.textContent;
  item.input.path.textContent = job.input;
  item.output.path.textContent = job.result || "";
  item.output.line.hidden = !job.result;
  item.openDirectory.hidden = !job.result;
  item.error.hidden = !job.error || verifying;
  item.error.textContent = job.error || "";
  item.status.className = "status " + job.status;
  const held = jobHeld(job);
  let status = verifying ? "校验中" : statusNames[job.status] || job.status;
  if (job.status === "skipped" && job.result) status = "已跳过 · 目标成品已存在";
  if (held && !verifying && (job.status === "waiting" || job.status === "running" && !job.canPause)) status = "等待继续";
  if (encoding && job.progress != null) status += " · " + Math.floor(job.progress) + "%";
  item.status.textContent = status;
  const active = jobUnfinished(job);
  item.buttons.pause.hidden = held || !(job.status === "waiting" || job.canPause);
  item.buttons.resume.hidden = !active || !held;
  item.buttons.cancel.hidden = !active;
  item.buttons.retry.hidden = job.status !== "failed" && job.status !== "canceled";
  item.buttons.reencode.hidden = job.status !== "skipped";
  item.buttons.delete.hidden = active;
  item.progress.hidden = !encoding;
  if (job.progress != null || job.status === "paused") item.progress.value = job.progress ?? 0;
  else item.progress.removeAttribute("value");
}

function completedNormally(job) {
  return (job.status === "done" || job.status === "skipped") && !job.error;
}

function clearableAbnormal(job) {
  return job.status === "failed" || job.status === "canceled"
    || ((job.status === "done" || job.status === "skipped") && Boolean(job.error));
}

function jobUnfinished(job) {
  return job.status === "waiting" || job.status === "running" || job.status === "paused";
}

function jobHeld(job) {
  return job.pauseOverride ?? queuePaused;
}

function renderJobs() {
  const unfinished = queueJobs.filter(jobUnfinished);
  $("queue-paused").hidden = !queuePaused;
  $("pause-all").hidden = queuePaused && unfinished.every(jobHeld);
  $("pause-all").disabled = bulkBusy || !unfinished.length;
  $("resume-all").hidden = !queuePaused && !unfinished.some(jobHeld);
  $("resume-all").disabled = bulkBusy;
  $("cancel-all").disabled = bulkBusy || !unfinished.length;
  $("clear-done").disabled = !queueJobs.some(completedNormally);
  $("clear-abnormal").disabled = !queueJobs.some(clearableAbnormal);
  const jobs = queueJobs.filter((job) => {
    if (queueFilter === "all") return true;
    if (queueFilter === "running") return jobUnfinished(job);
    if (queueFilter === "done") return completedNormally(job);
    if (queueFilter === "failed") return job.status === "failed" || job.status === "canceled" || Boolean(job.error);
    return job.status === queueFilter;
  });
  const pending = jobs.filter((job) => !completedNormally(job));
  const completed = jobs.filter(completedNormally);
  $("queue-count").textContent = pending.length + " 项";
  $("completed-count").textContent = completed.length + " 项";
  const list = $("jobs");
  const focused = list.contains(document.activeElement) ? document.activeElement : null;
  const currentRow = focused?.closest(".job");
  const groups = [
    [$("pending-jobs"), pendingPager.visible(pending)],
    [$("completed-jobs"), completedPager.visible(completed)],
  ];
  const visible = new Set(groups.flatMap(([, members]) => members.map((job) => job.id)));
  for (const [id, item] of jobRows) {
    if (!visible.has(id)) {
      item.row.remove();
      jobRows.delete(id);
    }
  }
  const empty = $("queue-empty");
  empty.hidden = jobs.length > 0;
  const message = queueFilter === "all" ? "暂无转换任务" : "此筛选下没有任务";
  if (empty.textContent !== message) empty.textContent = message;
  for (const [group, members] of groups) {
    group.parentElement.hidden = !members.length;
    let position = group.firstElementChild;
    for (const job of members) {
      if (!jobRows.has(job.id)) jobRows.set(job.id, createJobRow(job));
      const item = jobRows.get(job.id);
      const snapshot = JSON.stringify([job, queuePaused]);
      if (item.snapshot !== snapshot) {
        updateJobRow(item, job);
        item.snapshot = snapshot;
      }
      if (item.row !== position) group.insertBefore(item.row, position);
      position = item.row.nextElementSibling;
    }
  }
  if (focused && (!focused.isConnected || focused.hidden || document.activeElement !== focused)) {
    if (focused.isConnected && !focused.disabled && focused.getClientRects().length) {
      focused.focus({preventScroll: true});
      return;
    }
    const next = currentRow?.isConnected && [...currentRow.querySelectorAll("button")]
      .find((button) => !button.disabled && button.getClientRects().length);
    (next || document.querySelector('[data-filter][aria-pressed="true"]')).focus({preventScroll: true});
  }
}

for (const button of document.querySelectorAll("[data-filter]")) {
  button.addEventListener("click", () => {
    if (queueFilter !== button.dataset.filter) {
      pendingPager.page = 0;
      completedPager.page = 0;
    }
    queueFilter = button.dataset.filter;
    for (const item of document.querySelectorAll("[data-filter]")) {
      item.setAttribute("aria-pressed", String(item === button));
    }
    renderJobs();
  });
}

function renderEngine() {
  const active = config.engines[config.engine];
  $("engine-settings").hidden = !config.admin;
  const options = Object.entries(config.engines).map(([id, engine]) => {
    const option = new Option(engineNames[id] + (engine.ready ? "" : "（不可用）"), id);
    option.disabled = !engine.ready;
    return option;
  });
  $("engine-choice").replaceChildren(...options);
  $("engine-choice").value = config.engine;
  const details = [active?.error || active?.version || "引擎配置不适用于当前安装包"];
  if (active?.ready) {
    const hardwareCodecs = {vaapi: active.hardwareCodecs, qsv: active.qsvCodecs};
    for (const [method, supported] of Object.entries(hardwareCodecs)) {
      const codecs = supported?.map((codec) => codec.toUpperCase()).join("、");
      details.push(hardwareNames[method] + (codecs ? " 可用（" + codecs + "）" : " 未通过编码检测"));
    }
  }
  for (const [id, engine] of Object.entries(config.engines)) {
    if (id !== config.engine && engine.error) details.push(engineNames[id] + "：" + engine.error);
  }
  $("engine-info").textContent = details.join(" · ");
  updateOptions();
}
$("engine-choice").addEventListener("change", () => withBusy(async () => {
  try {
    const result = await api("config", {engine: $("engine-choice").value});
    config.engine = result.engine;
  } finally {
    renderEngine();
  }
}));
$("clear-done").addEventListener("click", jobAction(null, "clear"));
$("clear-abnormal").addEventListener("click", jobAction(null, "clear-abnormal"));
async function runQueueAction(action) {
  if (bulkBusy) return;
  bulkBusy = true;
  renderJobs();
  try {
    await api("jobs/" + action, {});
    if (action === "cancel") notice("已请求取消全部未完成任务", false, true);
    await updateJobs();
  } catch (error) {
    notice(error.message, true, true);
  } finally {
    bulkBusy = false;
    renderJobs();
    if (document.activeElement === document.body && !composer.open) {
      const button = $(queuePaused ? "resume-all" : "pause-all");
      (button.disabled || button.hidden ? $("new-job") : button).focus({preventScroll: true});
    }
  }
}
for (const action of ["pause", "resume"]) {
  $(action + "-all").addEventListener("click", () => runQueueAction(action));
}
const cancelQueue = $("cancel-queue");
$("cancel-all").addEventListener("click", () => {
  cancelQueue.returnValue = "";
  cancelQueue.showModal();
});
cancelQueue.addEventListener("close", () => {
  if (cancelQueue.returnValue === "cancel") runQueueAction("cancel");
});

fields.audioFormat.replaceChildren(...["aac", "opus", "flac"].map((value) => new Option(audioNames[value], value)));
updateOptions();
async function poll() {
  try {
    if (!config) {
      const result = await api("config");
      if (!result.engines || !result.engine) throw new Error("转码配置格式异常");
      config = result;
      $("app-version").textContent = "v" + config.version;
      renderEngine();
      if (!config.engines[config.engine]?.ready) notice($("engine-info").textContent, true);
      restoreAuthorization(authorization).catch((error) => notice(error.message, true));
    }
    await updateJobs();
  } catch (error) {
    connectionNotice(error);
  } finally {
    const active = $("connection-notice").hidden && queueJobs.some(jobUnfinished);
    const delay = active ? (document.hidden ? 5000 : 1500) : (document.hidden ? 15000 : 5000);
    setTimeout(poll, delay);
  }
}
const authorization = readAuthReturn();
poll();
