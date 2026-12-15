import fs from 'node:fs';
import { createRequire } from 'node:module';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import readline from 'node:readline';
import { fileURLToPath, pathToFileURL } from 'node:url';

const SENTINEL = process.env.MUTATOR_VITEST_SENTINEL || '__MUTATOR_VITEST_IPC__ ';
const rawStdoutWrite = process.stdout.write.bind(process.stdout);

const defaultExit = (code) => process.exit(code);

let ipcWrite = rawStdoutWrite;
let exitFn = defaultExit;
let vitest = null;
let specs = [];
let workerCwd = process.cwd();
let prunedProjects = false;
let closing = false;
let queue = Promise.resolve();

class PreserveOrderSequencer {
  constructor(ctx) {
    this.ctx = ctx;
  }
  async shard(files) {
    return files;
  }
  async sort(files) {
    return files;
  }
}

function setIpcWriter(fn = rawStdoutWrite) {
  ipcWrite = fn;
}

function setExitHandler(fn = defaultExit) {
  exitFn = fn;
}

function resetDriverState() {
  vitest = null;
  specs = [];
  workerCwd = process.cwd();
  prunedProjects = false;
  closing = false;
  queue = Promise.resolve();
  process.exitCode = 0;
}

function send(payload) {
  ipcWrite(`\n${SENTINEL}${JSON.stringify(payload)}\n`);
}

function toPosix(value) {
  return String(value).replace(/\\/g, '/');
}

function normalizePathKey(value) {
  const posix = toPosix(value);
  return process.platform === 'win32' ? posix.toLowerCase() : posix;
}

function toRelPosix(absPath, cwd) {
  if (!absPath) return '';
  const absP = toPosix(absPath);
  const cwdP = toPosix(cwd || process.cwd()).replace(/\/+$/, '');
  const absKey = normalizePathKey(absP);
  const cwdKey = normalizePathKey(cwdP);
  if (absKey.startsWith(`${cwdKey}/`)) {
    return absP.slice(cwdP.length + 1);
  }
  const rel = path.posix.relative(cwdP, absP);
  return rel && !rel.startsWith('..') ? rel : absP;
}

function trimTail(lines, maxBytes = 4096) {
  return lines.filter(Boolean).join('\n').slice(-maxBytes);
}

function errorText(err) {
  if (!err) return '';
  if (err.stack) return err.stack;
  if (err.message) return err.message;
  return String(err);
}

function collectVitestCandidates(cwd) {
  const anchor = path.join(cwd, 'package.json');
  const localReq = createRequire(anchor);
  const candidates = [];
  for (const id of ['vitest/node', 'vite-plus/test/node']) {
    try {
      candidates.push(localReq.resolve(id));
    } catch {}
  }
  try {
    const vpPkg = localReq.resolve('vite-plus/package.json');
    candidates.push(createRequire(vpPkg).resolve('vitest/node'));
  } catch {}
  return candidates;
}

async function importFirstAvailable(candidates) {
  for (const resolved of candidates) {
    try {
      return await import(pathToFileURL(resolved).href);
    } catch {}
  }
  return null;
}

async function loadVitestNode(cwd) {
  const loaded = await importFirstAvailable(collectVitestCandidates(cwd));
  if (loaded) return loaded;
  return await import('vitest/node');
}

function assignMappedKeys(target, source, keys, check) {
  for (const key of keys) {
    if (check(source[key])) target[key] = source[key];
  }
}

function shouldAttachRelated(msg) {
  if (!msg.relatedSource) return false;
  return !Array.isArray(msg.filters) || msg.filters.length === 0;
}

function applyOptionalCliFlags(cli, opts, msg) {
  if (Array.isArray(opts.project) && opts.project.length > 0) cli.project = opts.project;
  if (typeof opts.testTimeout === 'number') cli.testTimeout = opts.testTimeout;
  if (opts.passWithNoTests === true) cli.passWithNoTests = true;
  if (shouldAttachRelated(msg)) cli.related = [msg.relatedSource];
}

function buildCliOptions(msg) {
  const opts = msg.cliOptions || {};
  const cli = {
    watch: false,
    run: true,
    bail: 1,
    maxWorkers: 1,
    fileParallelism: false,
    ui: false,
    open: false,
    sharedViteServer: true,
    coverage: { enabled: false },
    reporters: [{ onInit() {} }],
    sequence: { sequencer: PreserveOrderSequencer },
    fsModuleCache: false,
    experimental: { fsModuleCache: false },
  };
  assignMappedKeys(cli, opts, ['config', 'testNamePattern', 'dir', 'root', 'environment', 'pool'], Boolean);
  assignMappedKeys(cli, opts, ['isolate', 'globals'], (v) => typeof v === 'boolean');
  applyOptionalCliFlags(cli, opts, msg);
  return cli;
}

function appendBraceToken(norm, i) {
  const close = norm.indexOf('}', i + 1);
  if (close <= i) return ['\\{', i];
  const alts = norm
    .slice(i + 1, close)
    .split(',')
    .map((s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'));
  return [`(?:${alts.join('|')})`, close];
}

function appendGlobToken(norm, i) {
  const ch = norm[i];
  if (ch === '*' && norm[i + 1] === '*') {
    return norm[i + 2] === '/' ? ['(?:.*/)?', i + 2] : ['.*', i + 1];
  }
  if (ch === '*') return ['[^/]*', i];
  if (ch === '?') return ['[^/]', i];
  if (ch === '{') return appendBraceToken(norm, i);
  return [/[.+^$()|[\]\\]/.test(ch) ? `\\${ch}` : ch, i];
}

function globToRegExp(pattern) {
  const norm = toPosix(pattern).replace(/^\.\//, '');
  let out = '^';
  for (let i = 0; i < norm.length; i += 1) {
    const [piece, nextIdx] = appendGlobToken(norm, i);
    out += piece;
    i = nextIdx;
  }
  return new RegExp(`${out}$`, process.platform === 'win32' ? 'i' : '');
}

function isConcreteFilterPath(filter) {
  return typeof filter === 'string' && filter.length > 0 && (filter.includes('/') || /\.[cm]?[jt]sx?$/.test(filter));
}

function matchesAnyGlob(relPosix, globs) {
  return Array.isArray(globs) && globs.some((g) => typeof g === 'string' && globToRegExp(g).test(relPosix));
}

function projectMatchesFilters(project, filterPaths) {
  const inc = project.test?.include;
  const exc = project.test?.exclude;
  return filterPaths.some((f) => matchesAnyGlob(f, inc) && !matchesAnyGlob(f, exc));
}

function hasPrunableProjects(projects, filters) {
  if (!Array.isArray(projects) || projects.length <= 1) return false;
  if (!Array.isArray(filters) || filters.length === 0 || !filters.every(isConcreteFilterPath)) return false;
  return projects.every((p) => p && typeof p === 'object' && Array.isArray(p.test?.include));
}

function pruneInlineProjectsConfig(userConfig, filters) {
  const projects = userConfig?.test?.projects;
  if (!hasPrunableProjects(projects, filters)) return false;
  const normFilters = filters.map((f) => toPosix(f).replace(/^\.\//, ''));
  const kept = projects.filter((p) => projectMatchesFilters(p, normFilters));
  if (kept.length === 0 || kept.length >= projects.length) return false;
  userConfig.test.projects = kept;
  return true;
}

function createProjectPrunePlugin(filters, onPruned) {
  return {
    name: 'mutator:prune-inline-projects',
    enforce: 'pre',
    config(userConfig) {
      if (pruneInlineProjectsConfig(userConfig, filters)) onPruned();
    },
  };
}

function pushAbsCandidates(raw, rootPosix, cwd, mutatedAbs) {
  const absPosix = toPosix(mutatedAbs);
  const relFromCwd = path.posix.relative(toPosix(cwd), absPosix);
  if (relFromCwd && !relFromCwd.startsWith('..')) {
    raw.push(path.posix.join(rootPosix, relFromCwd));
  }
  raw.push(absPosix);
  try {
    raw.push(toPosix(fs.realpathSync(mutatedAbs)));
  } catch {}
}

function collectCandidatePaths(vitestInstance, cwd, mutatedRel, mutatedAbs) {
  const raw = [];
  const cfgRoot = vitestInstance.config ? vitestInstance.config.root : null;
  const rootPosix = toPosix(cfgRoot || cwd);
  if (mutatedRel) raw.push(path.posix.join(rootPosix, toPosix(mutatedRel)));
  if (mutatedAbs) pushAbsCandidates(raw, rootPosix, cwd, mutatedAbs);
  return Array.from(new Set(raw.filter(Boolean)));
}

function invalidateExactCandidates(mg, candidates) {
  if (typeof mg.getModulesByFile !== 'function' || typeof mg.invalidateModule !== 'function') return;
  for (const p of candidates) {
    const mods = mg.getModulesByFile(p);
    if (!mods) continue;
    for (const mod of mods) mg.invalidateModule(mod);
  }
}

function invalidateWindowsCaseMap(mg, lowerTargets, isWin, matched) {
  if (!isWin || !(mg.fileToModulesMap instanceof Map)) return;
  if (typeof mg.invalidateModule !== 'function') return;
  for (const [fileKey, mods] of mg.fileToModulesMap.entries()) {
    if (!lowerTargets.has(String(fileKey).toLowerCase())) continue;
    matched.add(fileKey);
    for (const mod of mods) mg.invalidateModule(mod);
  }
}

function invalidateGraphInstance(mg, candidates, lowerTargets, isWin, matched) {
  if (!mg) return;
  invalidateExactCandidates(mg, candidates);
  invalidateWindowsCaseMap(mg, lowerTargets, isWin, matched);
}

function collectProjectGraphs(project) {
  const vite = project ? project.vite : null;
  if (!vite) return [];
  const graphs = [vite.moduleGraph];
  if (vite.environments) {
    for (const env of Object.values(vite.environments)) {
      if (env) graphs.push(env.moduleGraph);
    }
  }
  return graphs;
}

function invalidateGraphPaths(vitestInstance, candidates) {
  const isWin = process.platform === 'win32';
  const lowerTargets = new Set(isWin ? candidates.map((p) => p.toLowerCase()) : candidates);
  const matched = new Set(candidates);
  for (const project of vitestInstance.projects || []) {
    for (const mg of collectProjectGraphs(project)) {
      invalidateGraphInstance(mg, candidates, lowerTargets, isWin, matched);
    }
  }
  if (typeof vitestInstance.invalidateFile === 'function') {
    for (const p of matched) vitestInstance.invalidateFile(p);
  }
  return Array.from(matched);
}

function clearCollection(col) {
  if (col && typeof col.clear === 'function') col.clear();
}

function clearWatcherSets(watcher) {
  if (!watcher) return;
  clearCollection(watcher.changedTests);
  clearCollection(watcher.invalidates);
}

function notifyWatcherInvalidated(watcher, matched) {
  if (!watcher) return;
  for (const p of matched) {
    if (typeof watcher.handleFileChanged === 'function') watcher.handleFileChanged(p);
    if (watcher.invalidates && typeof watcher.invalidates.add === 'function') watcher.invalidates.add(p);
  }
  clearCollection(watcher.changedTests);
}

function clearVitestState(state) {
  if (!state) return;
  clearCollection(state.filesMap);
  clearCollection(state.idMap);
  clearCollection(state.errorsSet);
  clearCollection(state.pathsSet);
}

function resetVitestBeforeRun(vitestInstance, cwd, mutatedRel, mutatedAbs) {
  if (mutatedRel || mutatedAbs) {
    const candidates = collectCandidatePaths(vitestInstance, cwd, mutatedRel, mutatedAbs);
    clearWatcherSets(vitestInstance.watcher);
    const matched = invalidateGraphPaths(vitestInstance, candidates);
    notifyWatcherInvalidated(vitestInstance.watcher, matched);
  }
  clearVitestState(vitestInstance.state);
  process.exitCode = 0;
}

function recordModuleErrors(mod, counts, tailLines) {
  const modErrors = typeof mod.errors === 'function' ? mod.errors() : [];
  for (const err of modErrors) {
    counts.moduleFailures += 1;
    tailLines.push(errorText(err));
  }
  return modErrors.length;
}

function recordFailedTestCase(tc, result, counts, tailLines) {
  counts.failedTests += 1;
  if (!counts.failingTestId && tc.id) counts.failingTestId = String(tc.id);
  const firstErr = Array.isArray(result.errors) ? result.errors[0] : null;
  tailLines.push(`FAIL ${tc.fullName || tc.name}: ${errorText(firstErr)}`);
}

function recordTestCase(tc, counts, tailLines) {
  counts.totalTests += 1;
  const result = typeof tc.result === 'function' ? tc.result() : null;
  const state = result ? result.state : null;
  if (state === 'passed' || state === 'failed') counts.executedTests += 1;
  if (state === 'failed') recordFailedTestCase(tc, result, counts, tailLines);
}

function recordModuleTests(mod, counts, tailLines) {
  if (!mod.children || typeof mod.children.allTests !== 'function') return;
  for (const tc of mod.children.allTests()) {
    recordTestCase(tc, counts, tailLines);
  }
}

function recordTestModule(mod, counts, tailLines) {
  const errCount = recordModuleErrors(mod, counts, tailLines);
  const prevFailed = counts.failedTests;
  recordModuleTests(mod, counts, tailLines);
  const modFailed = typeof mod.ok === 'function' && mod.ok() === false;
  if (modFailed && errCount === 0 && counts.failedTests === prevFailed) {
    counts.moduleFailures += 1;
  }
}

function extractTestModules(res, vitestInstance) {
  if (res && res.testModules) return res.testModules;
  if (vitestInstance.state && typeof vitestInstance.state.getTestModules === 'function') {
    return vitestInstance.state.getTestModules();
  }
  return [];
}

function countUnhandledErrors(res, vitestInstance, counts, tailLines) {
  const resUnhandled = res && Array.isArray(res.unhandledErrors) ? res.unhandledErrors : [];
  for (const err of resUnhandled) tailLines.push(errorText(err));
  const stateErrors = vitestInstance.state && vitestInstance.state.errorsSet
    ? vitestInstance.state.errorsSet.size
    : 0;
  return resUnhandled.length + counts.moduleFailures + stateErrors;
}

function isModuleOk(mod) {
  if (typeof mod.ok === 'function') return mod.ok() !== false;
  return true;
}

function isRunPassing(counts, unhandledErrors, exitCode, testModules) {
  if (counts.failedTests !== 0 || unhandledErrors !== 0 || exitCode !== 0) return false;
  return testModules.every(isModuleOk);
}

function summarizeRun(res, vitestInstance) {
  const testModules = extractTestModules(res, vitestInstance);
  const counts = { totalTests: 0, executedTests: 0, failedTests: 0, moduleFailures: 0, failingTestId: null };
  const tailLines = [];
  for (const mod of testModules) recordTestModule(mod, counts, tailLines);
  const unhandledErrors = countUnhandledErrors(res, vitestInstance, counts, tailLines);
  const exitCode = process.exitCode || 0;
  return {
    testModules,
    totalTests: counts.totalTests,
    executedTests: counts.executedTests,
    failedTests: counts.failedTests,
    failingTestId: counts.failingTestId,
    unhandledErrors,
    exitCode,
    passed: isRunPassing(counts, unhandledErrors, exitCode, testModules),
    outputTail: trimTail(tailLines),
  };
}

function moduleDurationMs(mod) {
  const diag = typeof mod.diagnostic === 'function' ? mod.diagnostic() : null;
  if (!diag) return 0;
  return (Number(diag.duration) || 0) + (Number(diag.collectDuration) || 0) + (Number(diag.setupDuration) || 0);
}

function collectNumericIds(list) {
  return Array.isArray(list) ? list.filter((n) => typeof n === 'number') : [];
}

function readTestDurationMs(tc) {
  const tcDiag = typeof tc.diagnostic === 'function' ? tc.diagnostic() : null;
  return tcDiag ? Number(tcDiag.duration) || 0 : 0;
}

function extractTestDiag(tc, moduleHitsSet) {
  const meta = typeof tc.meta === 'function' ? tc.meta() : null;
  for (const id of collectNumericIds(meta?.__mutModuleHits)) moduleHitsSet.add(id);
  const fullName = tc.fullName || tc.name || '';
  return {
    concurrent: Boolean(tc.options?.concurrent === true),
    entry: {
      id: tc.id ? String(tc.id) : '',
      fullName: String(fullName),
      durationMs: readTestDurationMs(tc),
      hits: collectNumericIds(meta?.__mutHits),
    },
  };
}

function extractSingleSpecDiag(mod, cwd) {
  const moduleHitsSet = new Set();
  let hasConcurrent = false;
  const tests = [];
  const allTests = mod.children && typeof mod.children.allTests === 'function' ? mod.children.allTests() : [];
  for (const tc of allTests) {
    const parsed = extractTestDiag(tc, moduleHitsSet);
    if (parsed.concurrent) hasConcurrent = true;
    tests.push(parsed.entry);
  }
  return {
    relPath: toRelPosix(mod.moduleId || '', cwd),
    durationMs: moduleDurationMs(mod),
    hasConcurrent,
    moduleHits: Array.from(moduleHitsSet),
    tests,
  };
}

function extractSpecDiagnostics(testModules, cwd) {
  return (testModules || []).map((mod) => extractSingleSpecDiag(mod, cwd));
}

function sortSpecsShortestFirst(specList, specDiagnostics, cwd) {
  if (!Array.isArray(specDiagnostics) || specDiagnostics.length === 0) return;
  const durMap = new Map();
  for (const d of specDiagnostics) {
    durMap.set(normalizePathKey(d.relPath), d.durationMs);
  }
  specList.sort((a, b) => {
    const da = durMap.get(normalizePathKey(toRelPosix(a.moduleId || '', cwd))) ?? Number.MAX_SAFE_INTEGER;
    const db = durMap.get(normalizePathKey(toRelPosix(b.moduleId || '', cwd))) ?? Number.MAX_SAFE_INTEGER;
    return da - db;
  });
}

function buildRoutedSpecEntry(byRel, entry) {
  if (!entry || !entry.relPath) return null;
  const base = byRel.get(normalizePathKey(entry.relPath));
  if (!base) return null;
  const testIds = Array.isArray(entry.testIds) ? entry.testIds.filter(Boolean) : [];
  if (testIds.length > 0 && base.project && typeof base.project.createSpecification === 'function') {
    return base.project.createSpecification(base.moduleId, { testIds });
  }
  return base;
}

function resolveRoutedSpecs(baseSpecs, routeSpecs, cwd) {
  if (!Array.isArray(routeSpecs) || routeSpecs.length === 0) return null;
  const byRel = new Map(baseSpecs.map((s) => [normalizePathKey(toRelPosix(s.moduleId || '', cwd)), s]));
  const resolved = routeSpecs.map((entry) => buildRoutedSpecEntry(byRel, entry)).filter(Boolean);
  return resolved.length > 0 ? resolved : null;
}

function prependProjectSetupFile(project, normalized, snapshots) {
  if (!project || !project.config) return;
  const raw = project.config.setupFiles;
  const prev = Array.isArray(raw) ? [...raw] : (raw ? [raw] : []);
  snapshots.push([project.config, prev]);
  if (!prev.some((f) => normalizePathKey(f) === normalizePathKey(normalized))) {
    project.config.setupFiles = [normalized, ...prev];
  }
}

function attachProbeSetupFile(vitestInstance, probeSetupFile) {
  if (!probeSetupFile || !vitestInstance || !Array.isArray(vitestInstance.projects)) {
    return () => {};
  }
  const snapshots = [];
  const normalized = toPosix(probeSetupFile);
  for (const project of vitestInstance.projects) {
    prependProjectSetupFile(project, normalized, snapshots);
  }
  return () => {
    for (const [cfg, prev] of snapshots) cfg.setupFiles = prev;
  };
}

function findFailingModuleId(testModules) {
  const failing = testModules.find((m) => typeof m.ok === 'function' && !m.ok());
  return failing ? failing.moduleId : null;
}

function promoteFailingSpec(specList, testModules) {
  const failingId = findFailingModuleId(testModules);
  if (!failingId) return;
  const idx = specList.findIndex((s) => s.moduleId === failingId);
  if (idx > 0) {
    const [picked] = specList.splice(idx, 1);
    specList.unshift(picked);
  }
}

async function shutdown(code) {
  if (closing) return;
  closing = true;
  if (vitest) {
    await Promise.race([
      vitest.close().catch(() => {}),
      new Promise((resolve) => setTimeout(resolve, 500)),
    ]);
  }
  exitFn(code);
}

function failReply(id, kind, err) {
  const msg = typeof err === 'string' ? err : errorText(err);
  send({ v: 1, id, ok: false, kind, error: msg });
}

function hasRequiredVitestApi(instance) {
  if (!instance) return false;
  return (
    typeof instance.getRelevantTestSpecifications === 'function'
    && typeof instance.runTestSpecifications === 'function'
  );
}

async function createVitestInstance(mod, msg) {
  const cli = buildCliOptions(msg);
  const viteOverrides = { server: { watch: null } };
  if (msg.workerCacheDir) viteOverrides.cacheDir = msg.workerCacheDir;
  const explicitProject = Array.isArray(msg.cliOptions?.project) && msg.cliOptions.project.length > 0;
  if (msg.pruneProjects !== false && !explicitProject && Array.isArray(msg.filters) && msg.filters.length > 0) {
    viteOverrides.plugins = [createProjectPrunePlugin(msg.filters, () => { prunedProjects = true; })];
  }
  const instance = await mod.createVitest('test', cli, viteOverrides, {
    stdout: process.stderr,
    stderr: process.stderr,
  });
  if (instance) {
    instance.sequencer = new PreserveOrderSequencer(instance);
  }
  return instance;
}

async function handleInit(msg) {
  workerCwd = msg.cwd || process.cwd();
  prunedProjects = false;
  let mod;
  try {
    mod = await loadVitestNode(workerCwd);
  } catch (err) {
    return failReply(msg.id, 'unsupported', err);
  }
  if (!mod || typeof mod.createVitest !== 'function') {
    return failReply(msg.id, 'unsupported', 'vitest/node lacks createVitest');
  }
  try {
    vitest = await createVitestInstance(mod, msg);
    if (!hasRequiredVitestApi(vitest)) {
      return failReply(msg.id, 'unsupported', 'Vitest version lacks getRelevantTestSpecifications/runTestSpecifications');
    }
    specs = await vitest.getRelevantTestSpecifications(msg.filters || []);
    if (specs.length === 0) return failReply(msg.id, 'no_specs', 'No matching test specifications');
    send({ v: 1, id: msg.id, ok: true, kind: 'ready', specCount: specs.length });
  } catch (err) {
    failReply(msg.id, 'init_failed', err);
  }
}

function invalidateFileMapEntries(mg, invalidated) {
  if (!(mg.fileToModulesMap instanceof Map)) return;
  for (const [fileKey, mods] of mg.fileToModulesMap.entries()) {
    const keyPosix = toPosix(fileKey);
    if (keyPosix.includes('/node_modules/')) continue;
    invalidated.add(keyPosix);
    for (const mod of mods) mg.invalidateModule(mod);
  }
}

function invalidateIdMapEntries(mg) {
  if (!(mg.idToModuleMap instanceof Map)) return;
  for (const [modId, mod] of mg.idToModuleMap.entries()) {
    if (!toPosix(modId).includes('/node_modules/')) mg.invalidateModule(mod);
  }
}

function invalidateGraphSourceEntries(mg, invalidated) {
  if (!mg || typeof mg.invalidateModule !== 'function') return;
  invalidateFileMapEntries(mg, invalidated);
  invalidateIdMapEntries(mg);
}

function invalidateProjectSourceModules(vitestInstance) {
  const invalidated = new Set();
  for (const project of vitestInstance.projects || []) {
    for (const mg of collectProjectGraphs(project)) {
      invalidateGraphSourceEntries(mg, invalidated);
    }
  }
  if (typeof vitestInstance.invalidateFile === 'function') {
    for (const p of invalidated) vitestInstance.invalidateFile(p);
  }
  return Array.from(invalidated);
}

function invalidateFileItems(vitestInstance, cwd, items) {
  if (!Array.isArray(items)) return;
  for (const item of items) {
    if (!item) continue;
    const candidates = collectCandidatePaths(vitestInstance, cwd, item.rel || null, item.abs || null);
    if (candidates.length > 0) {
      const matched = invalidateGraphPaths(vitestInstance, candidates);
      notifyWatcherInvalidated(vitestInstance.watcher, matched);
    }
  }
}

function resetVitestForRetarget(vitestInstance, msg) {
  clearWatcherSets(vitestInstance.watcher);
  invalidateFileItems(vitestInstance, workerCwd, msg.restoreFiles);
  notifyWatcherInvalidated(vitestInstance.watcher, invalidateProjectSourceModules(vitestInstance));
  clearVitestState(vitestInstance.state);
  if (typeof vitestInstance.clearSpecificationsCache === 'function') {
    vitestInstance.clearSpecificationsCache();
  }
  if (vitestInstance.config) {
    vitestInstance.config.changed = false;
    vitestInstance.config.related = shouldAttachRelated(msg) ? [msg.relatedSource] : undefined;
  }
  vitestInstance.sequencer = new PreserveOrderSequencer(vitestInstance);
}

async function handleRetarget(msg) {
  if (!vitest) return failReply(msg.id, 'error', 'Vitest not initialized');
  try {
    resetVitestForRetarget(vitest, msg);
    specs = await vitest.getRelevantTestSpecifications(msg.filters || []);
    if (specs.length === 0) {
      const kind = prunedProjects ? 'pruned_project_miss' : 'no_specs';
      const detail = prunedProjects ? 'Retarget filters did not match pruned inline projects' : 'No matching test specifications';
      return failReply(msg.id, kind, detail);
    }
    send({ v: 1, id: msg.id, ok: true, kind: 'ready', specCount: specs.length });
  } catch (err) {
    failReply(msg.id, 'error', err);
  }
}

async function handleWiden(msg) {
  if (!vitest) return failReply(msg.id, 'error', 'Vitest not initialized');
  try {
    vitest.config.related = undefined;
    vitest.config.changed = false;
    specs = await vitest.globTestSpecifications([]);
    if (specs.length === 0) return failReply(msg.id, 'no_specs', 'No test specifications after widening');
    send({ v: 1, id: msg.id, ok: true, kind: 'ready', specCount: specs.length });
  } catch (err) {
    failReply(msg.id, 'error', err);
  }
}

function sendRunResult(id, seconds, summary, dirty, extra = {}) {
  const payload = {
    v: 1,
    id,
    ok: true,
    kind: 'result',
    passed: summary.passed,
    dirty,
    failedTests: summary.failedTests,
    totalTests: summary.totalTests,
    executedTests: summary.executedTests ?? summary.totalTests,
    unhandledErrors: summary.unhandledErrors,
    seconds,
    outputTail: summary.outputTail,
  };
  if (extra.failingSpecRel) payload.failingSpecRel = extra.failingSpecRel;
  if (extra.failingTestId) payload.failingTestId = extra.failingTestId;
  if (extra.specDiagnostics) payload.specDiagnostics = extra.specDiagnostics;
  send(payload);
}

function isZeroExecution(summary) {
  if (summary.testModules.length !== 0) return false;
  return summary.failedTests === 0 && summary.unhandledErrors === 0 && summary.exitCode === 0;
}

async function runSpecsWithFallback(runSpecs, routed, msg) {
  const res = await vitest.runTestSpecifications(runSpecs, false);
  const summary = summarizeRun(res, vitest);
  const needsFullFallback = Boolean(routed)
    && summary.executedTests === 0
    && summary.failedTests === 0
    && summary.unhandledErrors === 0;
  if (!needsFullFallback) return summary;
  const fullSpecs = resolveRoutedSpecs(specs, msg.routeSpecs.map((r) => ({ relPath: r.relPath })), workerCwd) || specs;
  clearVitestState(vitest.state);
  process.exitCode = 0;
  return summarizeRun(await vitest.runTestSpecifications(fullSpecs, false), vitest);
}

function buildRunExtra(summary, routed, msg) {
  const extra = {};
  if (!summary.passed) {
    const failingId = findFailingModuleId(summary.testModules);
    if (failingId) extra.failingSpecRel = toRelPosix(failingId, workerCwd);
    if (summary.failingTestId) extra.failingTestId = summary.failingTestId;
    if (!routed) promoteFailingSpec(specs, summary.testModules);
  }
  if (msg.collectDiagnostics === true) {
    extra.specDiagnostics = extractSpecDiagnostics(summary.testModules, workerCwd);
    if (msg.sortShortestFirst === true) sortSpecsShortestFirst(specs, extra.specDiagnostics, workerCwd);
  }
  return extra;
}

async function handleRun(msg) {
  if (!vitest) return failReply(msg.id, 'error', 'Vitest not initialized');
  const t0 = performance.now();
  resetVitestBeforeRun(vitest, workerCwd, msg.mutatedFileRel || null, msg.mutatedFileAbs || null);
  invalidateFileItems(vitest, workerCwd, msg.extraMutatedFiles);
  const detachProbe = attachProbeSetupFile(vitest, msg.probeSetupFile || null);
  const routed = resolveRoutedSpecs(specs, msg.routeSpecs, workerCwd);
  try {
    const summary = await runSpecsWithFallback(routed || specs, routed, msg);
    const seconds = (performance.now() - t0) / 1000;
    if (isZeroExecution(summary)) return failReply(msg.id, 'error', 'zero test modules executed');
    sendRunResult(msg.id, seconds, summary, false, buildRunExtra(summary, routed, msg));
  } catch (err) {
    const seconds = (performance.now() - t0) / 1000;
    sendRunResult(
      msg.id,
      seconds,
      { passed: false, failedTests: 0, totalTests: 0, executedTests: 0, unhandledErrors: 1, outputTail: errorText(err) },
      true,
    );
  } finally {
    detachProbe();
  }
}

async function dispatchMessage(msg) {
  switch (msg.op) {
    case 'init':
      return handleInit(msg);
    case 'retarget':
      return handleRetarget(msg);
    case 'widen':
      return handleWiden(msg);
    case 'run':
      return handleRun(msg);
    case 'close':
      send({ v: 1, id: msg.id, ok: true, kind: 'closed' });
      return shutdown(0);
    default: {
      const id = msg.id ?? -1;
      send({ v: 1, id, ok: false, kind: 'error', error: `unknown op: ${msg.op}` });
    }
  }
}

async function processInputLine(line) {
  const trimmed = line.trim();
  if (!trimmed) return;
  let msg;
  try {
    msg = JSON.parse(trimmed);
  } catch (err) {
    send({ v: 1, id: -1, ok: false, kind: 'error', error: `invalid JSON request: ${err}` });
    return;
  }
  await dispatchMessage(msg);
}

function isDirectEntry() {
  const entry = process.argv[1];
  if (!entry) return false;
  const selfPath = path.resolve(fileURLToPath(import.meta.url));
  const argPath = path.resolve(entry);
  if (process.platform === 'win32') {
    return selfPath.toLowerCase() === argPath.toLowerCase();
  }
  return selfPath === argPath;
}

function startIpcLoop() {
  process.stdout.write = process.stderr.write.bind(process.stderr);
  const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
  rl.on('line', (line) => {
    queue = queue.then(() => processInputLine(line));
  });
  rl.on('close', () => {
    void shutdown(0);
  });
  process.stdin.on('close', () => {
    void shutdown(0);
  });
}

if (isDirectEntry()) {
  startIpcLoop();
}

export {
  PreserveOrderSequencer,
  SENTINEL,
  attachProbeSetupFile,
  buildCliOptions,
  collectCandidatePaths,
  dispatchMessage,
  errorText,
  extractSpecDiagnostics,
  handleInit,
  handleRetarget,
  handleRun,
  handleWiden,
  invalidateGraphPaths,
  isDirectEntry,
  loadVitestNode,
  processInputLine,
  promoteFailingSpec,
  pruneInlineProjectsConfig,
  resetDriverState,
  resetVitestBeforeRun,
  resolveRoutedSpecs,
  send,
  setExitHandler,
  setIpcWriter,
  shutdown,
  sortSpecsShortestFirst,
  summarizeRun,
  toPosix,
  toRelPosix,
  trimTail,
};
