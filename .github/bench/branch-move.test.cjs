// #937: runs created before the branch move named the 2.x line `main` and the
// 3.x line `v3`. "Report regression" must read them under the new names, so a
// new `main` (3.x) alert never pairs with an old 2.x run, and each line's
// alert streak continues across the move. No network or GitHub writes.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const workflow = fs.readFileSync(path.join(__dirname, '../workflows/bench.yml'), 'utf8');
const [nativeJob, bindingJob] = workflow.split('\n  bindings:\n');
const movedAt = /^  BRANCH_MOVED_AT: '([^']+)'$/m.exec(workflow)[1];
const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;

function script(job) {
  const step = job.split('      - name: Report regression\n')[1];
  assert.ok(step, 'missing Report regression step');
  return step.split('          script: |\n')[1].split(/\n      - |\n\n      # /)[0].replace(/^            /gm, '').trimEnd();
}

test('BRANCH_MOVED_AT is a valid UTC timestamp', () => {
  assert.match(movedAt, /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$/);
  assert.ok(!Number.isNaN(Date.parse(movedAt)));
});

const before = new Date(Date.parse(movedAt) - 3600e3).toISOString();
const after = new Date(Date.parse(movedAt) + 3600e3).toISOString();

async function report(job, {ref, suite, runs, logs, alertFile}) {
  const calls = [], warnings = [], visited = [];
  const github = {rest: {actions: {
    listWorkflowRuns: async () => ({data: {workflow_runs: runs}}),
    listJobsForWorkflowRun: async ({run_id}) => {
      visited.push(run_id);
      return {data: {jobs: [{id: run_id, name: `bench / ${suite}`, status: 'completed', conclusion: 'success'}]}};
    },
    downloadJobLogsForWorkflowRun: async ({job_id}) => ({data: logs[job_id] || ''}),
  }, issues: {
    listForRepo: async () => ({data: []}),
    create: async args => { calls.push(args); return {data: {number: 1}}; },
    createComment: async args => { calls.push(args); },
    update: async () => {},
  }}};
  const summary = {addHeading() {return this;}, addRaw() {return this;}, addList() {return this;}, addBreak() {return this;}, async write() {}};
  const original = {...process.env};
  Object.assign(process.env, {SUITE: suite, BENCH_REF: ref, BENCH_SHA: 'a'.repeat(40), BRANCH_MOVED_AT: movedAt});
  try {
    await new AsyncFunction('require', 'github', 'context', 'core', 'console', script(job))(
      () => ({readFileSync: () => alertFile}), github,
      {repo: {owner: 'test', repo: 'test'}, runId: 100, serverUrl: 'https://example.com'},
      {warning: m => warnings.push(m), summary}, {log() {}});
  } finally {
    for (const key of ['SUITE', 'BENCH_REF', 'BENCH_SHA', 'BRANCH_MOVED_AT']) {
      if (original[key] === undefined) delete process.env[key]; else process.env[key] = original[key];
    }
  }
  return {calls, warnings, visited};
}

const alert = id => `- ${id} (Latency): https://bencher.dev/console/projects/minigraf/alerts/1`;

for (const [ref, expectedPrior] of [['main', 98], ['v2.x', 99]]) {
  test(`native ${ref} pairs only with the same line's run from before the move`, async () => {
    const id = 'query/example';
    const runs = [
      {id: 100, display_title: `Nightly Benchmarks (${ref})`, created_at: after},
      {id: 99, display_title: 'Nightly Benchmarks (main)', created_at: before, html_url: 'prior-99'}, // 2.x
      {id: 98, display_title: 'Nightly Benchmarks (v3)', created_at: before, html_url: 'prior-98'},   // 3.x
    ];
    const logs = {99: alert(id), 98: alert(id)};
    const {calls, visited} = await report(nativeJob, {ref, suite: 'query', runs, logs, alertFile: alert(id)});
    assert.deepEqual(visited, [expectedPrior]);
    assert.equal(calls.length, 1);
    assert.equal(calls[0].title, `Benchmark regression: query (${ref})`);
    assert.match(calls[0].body, new RegExp(`Previous run:\\*\\* prior-${expectedPrior}`));
  });
}

test('native main after the move never reads an old 2.x run titled main', async () => {
  const runs = [
    {id: 100, display_title: 'Nightly Benchmarks (main)', created_at: after},
    {id: 99, display_title: 'Nightly Benchmarks (main)', created_at: before, html_url: 'prior-99'},
  ];
  const {calls, visited} = await report(nativeJob, {ref: 'main', suite: 'query', runs, logs: {99: alert('query/x')}, alertFile: alert('query/x')});
  assert.deepEqual(visited, []);
  assert.equal(calls.length, 0);
});

for (const binding of ['jvm', 'wasi']) test(`${binding} continues the 3.x streak from a v3 run before the move`, async () => {
  const suite = `binding_${binding}`, id = `binding/${binding}/example`;
  const testbed = `binding-${binding}-ubuntu24-v1`;
  const runs = [
    {id: 100, display_title: 'Nightly Benchmarks (main)', created_at: after},
    {id: 99, display_title: 'Nightly Benchmarks (main)', created_at: before, html_url: 'prior-99'}, // 2.x: skipped
    {id: 98, display_title: 'Nightly Benchmarks (v3)', created_at: before, html_url: 'prior-98'},
  ];
  const logs = {98: `History branch: v3; testbed: ${testbed};\n${alert(id)}`};
  const {calls, visited} = await report(bindingJob, {ref: 'main', suite, runs, logs, alertFile: alert(id)});
  assert.deepEqual(visited, [98]);
  assert.equal(calls.length, 1);
  assert.match(calls[0].body, /Previous run:\*\* prior-98/);
});

for (const binding of ['jvm', 'wasi']) test(`${binding} after the move requires the main history name`, async () => {
  const suite = `binding_${binding}`, id = `binding/${binding}/example`;
  const testbed = `binding-${binding}-ubuntu24-v1`;
  const runs = [
    {id: 100, display_title: 'Nightly Benchmarks (main)', created_at: after},
    {id: 98, display_title: 'Nightly Benchmarks (main)', created_at: after, html_url: 'prior-98'},
  ];
  for (const [history, reported] of [['main', 1], ['v3', 0]]) {
    const logs = {98: `History branch: ${history}; testbed: ${testbed};\n${alert(id)}`};
    const {calls} = await report(bindingJob, {ref: 'main', suite, runs, logs, alertFile: alert(id)});
    assert.equal(calls.length, reported, history);
  }
});
