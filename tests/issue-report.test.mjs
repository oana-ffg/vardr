import assert from 'node:assert/strict';
import {webcrypto} from 'node:crypto';
import {readFileSync} from 'node:fs';
import {test} from 'node:test';
import {runInNewContext} from 'node:vm';

const markup = readFileSync(new URL('../src/ui.html', import.meta.url), 'utf8');
const script = readFileSync(new URL('../src/issue-report.js', import.meta.url), 'utf8');
const apiScript = markup.slice(markup.indexOf('async function api('), markup.indexOf('\nconst issueReport='));
const endpoint = '/api/issue-report';
const flush = () => new Promise(resolve => setImmediate(resolve));

class Control extends EventTarget {
    constructor(attributes) {
        super();
        this.hidden = /\bhidden\b/.test(attributes);
        this.checked = /\bchecked\b/.test(attributes);
        this.disabled = /\bdisabled\b/.test(attributes);
        this.value = this.textContent = '';
    }

    fire(type) {
        this.dispatchEvent(new Event(type, {cancelable: true}));
        return this['on' + type]?.();
    }

    showModal() { this.open = true; }
    close() { this.open = false; this.fire('close'); }
    focus() {}
}

function dashboard(t, handle) {
    t.mock.timers.enable({apis: ['Date', 'setTimeout']});
    const controls = new Map(
        [...markup.matchAll(/<[^<>]+\bid="([^"]+)"[^<>]*>/g)]
            .map(([attributes, id]) => [id, new Control(attributes)]),
    );
    const control = id => controls.get(id);
    control('issue-form').reset = () => {
        for (const id of ['issue-summary', 'issue-description', 'issue-reply']) control(id).value = '';
        control('issue-include-logs').checked = false;
    };
    const calls = [];
    const clipboard = [];
    const document = {getElementById: control};
    const fetch = async (path, {body: payload}) => {
        const body = payload ? JSON.parse(payload) : undefined;
        calls.push({path, body});
        const result = await handle(path, body);
        return result instanceof Response ? result : Response.json(result);
    };
    const {hasDraft} = runInNewContext(script + '\n' + apiScript + '\nsetupIssueReport((path, body, options) => api(path, body, "local", options), metadata);', {
        document, fetch, token: 'test-token',
        metadata: {project: 'vardr', appVersion: '0.5.2', os: 'macos aarch64'},
        window: new EventTarget(),
        crypto: webcrypto,
        navigator: {clipboard: {writeText: async text => clipboard.push(text)}},
        Date, setTimeout, clearTimeout,
    });
    return {control, clipboard, calls, hasDraft};
}

test('diagnostics default off and a stale preview can never opt the user back in', async t => {
    let finishPreview;
    const {control, calls} = dashboard(t, (path, body) => {
        if (path === endpoint + '/diagnostics') {
            return new Promise(resolve => { finishPreview = resolve; });
        }
        assert.equal(path, endpoint);
        assert.equal(body.includeLogs, false);
        assert.equal(Object.hasOwn(body, 'previewId'), false);
        return {state: 'submitted'};
    });

    await control('report-issue').fire('click');
    assert.equal(control('issue-include-logs').checked, false);
    assert.deepEqual(calls, []);
    assert.equal(control('issue-preview-box').hidden, true);

    control('issue-include-logs').checked = true;
    const pending = control('issue-include-logs').fire('change');
    assert.equal(control('issue-send').disabled, true);
    control('issue-include-logs').checked = false;
    await control('issue-include-logs').fire('change');
    finishPreview({text: 'Stale preview', previewId: 'stale'});
    await pending;
    assert.equal(control('issue-preview-box').hidden, true);
    assert.equal(control('issue-preview').textContent, '');

    control('issue-description').value = 'The dashboard froze.';
    control('issue-form').fire('submit');
    await flush();
    assert.match(control('issue-status').textContent, /was submitted/);
});

test('a draft is unsaved work until it is submitted', async t => {
    const {control, hasDraft} = dashboard(t, () => ({state: 'submitted'}));
    control('report-issue').fire('click');
    assert.equal(hasDraft(), false);
    control('issue-description').value = 'The dashboard froze.';
    control('issue-close').fire('click');
    assert.equal(hasDraft(), true);
    control('issue-form').fire('submit');
    await flush();
    assert.match(control('issue-status').textContent, /was submitted/);
    control('issue-close').fire('click');
    assert.equal(hasDraft(), false);
});

test('retry waits, retains the exact preview and ID, and copies diagnostics separately', async t => {
    let starts = 0;
    const text = 'Vardr 0.5.2\nOS: macos aarch64\n- Failed · 12 ms · exit code 1';
    const {control, calls, clipboard} = dashboard(t, (path, body) => {
        if (path === endpoint + '/diagnostics') return {previewId: 'preview-1', text};
        if (path === endpoint && body) return {state: 'running', attemptId: String(++starts)};
        assert.match(path, /\/status\/\d+$/);
        return starts === 1
            ? {state: 'failed', error: 'report_pending', message: 'Still processing.', retryAfterSeconds: 30}
            : {state: 'submitted'};
    });
    control('report-issue').fire('click');
    await flush();
    control('issue-summary').value = 'Dashboard freeze';
    control('issue-description').value = 'The dashboard froze.';
    control('issue-reply').value = 'private@example.com';
    control('issue-include-logs').checked = true;
    await control('issue-include-logs').fire('change');
    assert.equal(control('issue-preview').textContent, text);
    assert.equal(control('issue-preview').hidden, false);

    control('issue-form').fire('submit');
    await flush();
    t.mock.timers.tick(300);
    await flush();
    assert.equal(control('issue-status').textContent.includes('Retry is available'), true);
    assert.equal(control('issue-error').textContent, 'Still processing.');
    assert.equal(control('issue-description').value, 'The dashboard froze.');
    assert.equal(control('issue-fallback').hidden, false);

    control('issue-form').fire('submit');
    assert.equal(starts, 1);
    control('issue-copy').fire('click');
    control('issue-copy-logs').fire('click');
    await flush();
    const [first] = calls.filter(call => call.path === endpoint && call.body).map(call => call.body);
    assert.equal(first.previewId, 'preview-1');
    assert.equal(first.includeLogs, true);
    assert.match(first.reportId, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
    assert.equal(clipboard[0], `Project: vardr\nVersion: 0.5.2\nOS: macos aarch64\nReport ID: ${first.reportId}\nSummary: Dashboard freeze\n\nThe dashboard froze.`);
    assert.equal(clipboard[1], text);

    const description = control('issue-description');
    description.value = 'Edited temporarily.';
    control('issue-form').fire('input');
    description.value = 'The dashboard froze.';
    control('issue-form').fire('input');
    t.mock.timers.tick(30_000);
    assert.equal(control('issue-send').disabled, false);
    control('issue-form').fire('submit');
    await flush();
    t.mock.timers.tick(300);
    await flush();
    const [, retry] = calls.filter(call => call.path === endpoint && call.body).map(call => call.body);
    assert.deepEqual(retry, first);
    assert.equal(calls.filter(call => call.path.endsWith('/diagnostics')).length, 1);
    assert.match(control('issue-status').textContent, /was submitted/);
});

test('cancel uses the active attempt and keeps the draft', async t => {
    let cancelled = false;
    const {control, calls} = dashboard(t, (path, body) => {
        if (path === endpoint) return {state: 'running', attemptId: 'active-attempt'};
        if (path === endpoint + '/cancel') {
            assert.equal(body.attemptId, 'active-attempt');
            cancelled = true;
            return {};
        }
        return {state: cancelled ? 'cancelled' : 'running'};
    });
    control('report-issue').fire('click');
    await flush();
    control('issue-description').value = 'Please help.';
    control('issue-form').fire('submit');
    await flush();
    assert.equal(control('issue-cancel').disabled, false);
    await control('issue-cancel').fire('click');
    t.mock.timers.tick(300);
    await flush();
    assert.match(control('issue-error').textContent, /cancelled/);
    assert.equal(control('issue-send').disabled, false);
    assert.equal(control('issue-description').value, 'Please help.');
    assert.equal(calls.filter(call => call.path === endpoint && call.body).length, 1);
});

test('after 23 hours an ambiguous report can be copied and edited details get a new ID', async t => {
    let starts = 0;
    const {control, calls} = dashboard(t, path => {
        if (path === endpoint) return {state: 'running', attemptId: String(++starts)};
        return {state: 'failed', error: 'network_error', message: 'Response lost.'};
    });
    control('report-issue').fire('click');
    await flush();
    const description = control('issue-description');
    description.value = 'Please help.';
    control('issue-form').fire('submit');
    await flush();
    t.mock.timers.tick(300);
    await flush();
    t.mock.timers.tick(23 * 60 * 60 * 1000);
    assert.match(control('issue-error').textContent, /23-hour retry window has ended/);
    assert.equal(control('issue-send').disabled, true);
    assert.equal(control('issue-fallback').hidden, false);
    assert.equal(description.value, 'Please help.');
    control('issue-form').fire('submit');
    assert.equal(starts, 1);
    description.value = 'A different issue.';
    control('issue-form').fire('input');
    control('issue-form').fire('submit');
    await flush();
    t.mock.timers.tick(300);
    await flush();
    const [first, second] = calls.filter(call => call.path === endpoint && call.body).map(call => call.body);
    assert.notEqual(first.reportId, second.reportId);
});

test('a report ID conflict requires an explicit separate report to reuse the details', async t => {
    const {control, calls} = dashboard(t, () => ({
        state: 'failed',
        error: 'report_id_conflict',
        message: 'This report ID belongs to an unresolved submission.',
    }));
    control('report-issue').fire('click');
    control('issue-description').value = 'Dashboards are empty.';
    control('issue-form').fire('submit');
    await flush();
    assert.equal(control('issue-send').disabled, true);
    assert.equal(control('issue-separate').hidden, false);
    assert.match(control('issue-error').textContent, /unresolved submission/);
    control('issue-form').fire('submit');
    assert.equal(calls.length, 1);
    control('issue-separate').fire('click');
    control('issue-form').fire('submit');
    await flush();
    assert.equal(calls.length, 2);
    assert.notEqual(calls[0].body.reportId, calls[1].body.reportId);
    assert.equal(calls[0].body.message, calls[1].body.message);
});

test('a duplicate wait follows only the matching draft across a separate successful report', async t => {
    let starts = 0;
    const {control, calls} = dashboard(t, path => {
        if (path === endpoint) {
            return {state: 'running', attemptId: String(++starts)};
        }
        return starts === 1
            ? {state: 'failed', error: 'duplicate_report', message: 'Identical report already received.', retryAfterSeconds: 30}
            : {state: 'submitted'};
    });
    const submit = async () => {
        control('issue-form').fire('submit');
        await flush();
        t.mock.timers.tick(300);
        await flush();
    };
    const edit = value => {
        control('issue-description').value = value;
        control('issue-form').fire('input');
    };
    const original = 'The dashboard froze.';
    control('report-issue').fire('click');
    edit(original);
    await submit();
    assert.equal(control('issue-send').disabled, true);

    edit('Deleting a job failed.');
    assert.equal(control('issue-send').disabled, false);
    await submit();
    assert.equal(control('issue-send').hidden, true);
    control('issue-close').fire('click');

    control('report-issue').fire('click');
    edit(original);
    assert.equal(control('issue-send').disabled, true);
    assert.equal(control('issue-error').textContent, 'Identical report already received.');
    assert.equal(control('issue-fallback').hidden, false);
    t.mock.timers.tick(30_000);
    assert.equal(control('issue-send').disabled, false);
    await submit();
    const [first, different, retried] = calls.filter(call => call.path === endpoint).map(call => call.body);
    assert.notEqual(first.reportId, different.reportId);
    assert.deepEqual(retried, first);
});

test('local HTTP client errors leave the draft eligible for a first submission', async t => {
    const {control, calls} = dashboard(t, () => {
        switch (calls.length) {
            case 1: return Response.json({error: 'The dashboard rejected this JSON.'}, {status: 400});
            case 2: return new Response('Forbidden', {status: 403});
            default: throw new TypeError('Fetch failed');
        }
    });
    control('report-issue').fire('click');
    control('issue-description').value = 'Please help.';
    for (const expected of ['The dashboard rejected this JSON.', 'Request failed (HTTP 403).']) {
        control('issue-form').fire('submit');
        await flush();
        assert.equal(control('issue-error').textContent, expected);
        assert.equal(control('issue-send').textContent, 'Submit report');
        assert.equal(control('issue-send').disabled, false);
    }
    control('issue-form').fire('submit');
    await flush();
    assert.match(control('issue-error').textContent, /lost the submission response/);
    assert.equal(control('issue-send').textContent, 'Retry report');
    assert.equal(new Set(calls.map(call => call.body.reportId)).size, 1);
});

test('a local HTTP error during polling keeps the original report eligible for retry', async t => {
    let starts = 0;
    const {control, calls} = dashboard(t, path => {
        if (path === endpoint) {
            return {state: 'running', attemptId: String(++starts)};
        }
        return starts === 1
            ? Response.json({error: 'Missing dashboard token'}, {status: 403})
            : {state: 'submitted'};
    });
    control('report-issue').fire('click');
    control('issue-description').value = 'Please help.';
    control('issue-form').fire('submit');
    await flush();
    t.mock.timers.tick(300);
    await flush();
    assert.match(control('issue-error').textContent, /^Missing dashboard token\. The report outcome is unknown\./);
    assert.equal(control('issue-send').textContent, 'Retry report');
    control('issue-form').fire('submit');
    await flush();
    t.mock.timers.tick(300);
    await flush();
    const [first, retry] = calls.filter(call => call.path === endpoint).map(call => call.body);
    assert.deepEqual(retry, first);
    assert.equal(control('issue-send').hidden, true);
});
