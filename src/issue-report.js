function setupIssueReport(request, metadata) {
    const byId = id => document.getElementById(id);
    const dialog = byId('issue-report');
    const form = byId('issue-form');
    const fields = byId('issue-fields');
    const summary = byId('issue-summary');
    const description = byId('issue-description');
    const reply = byId('issue-reply');
    const includeLogs = byId('issue-include-logs');
    const previewBox = byId('issue-preview-box');
    const previewText = byId('issue-preview');
    const previewError = byId('issue-preview-error');
    const reloadPreview = byId('issue-reload-preview');
    const status = byId('issue-status');
    const error = byId('issue-error');
    const fallback = byId('issue-fallback');
    const copyReport = byId('issue-copy');
    const copyLogs = byId('issue-copy-logs');
    const copyStatus = byId('issue-copy-status');
    const manualCopy = byId('issue-manual-copy');
    const separateReport = byId('issue-separate');
    const send = byId('issue-send');
    const close = byId('issue-close');
    const cancel = byId('issue-cancel');
    const endpoint = '/api/issue-report';
    const retryWindow = 23 * 60 * 60 * 1000;
    const sharedCooldownErrors = new Set(['rate_limited', 'report_pending', 'delivery_failed', 'service_unavailable']);

    // Keep details and IDs in this page's memory for retry, including when
    // someone closes the dialog or edits and then restores the original text.
    const attempts = new Map();
    let preview, active, cooldownUntil = 0, refreshTimer;
    let preparing = false, submitted = false, loadingPreview = false;
    let showFallback = false, requestError = '', previewRequest = 0, previewInvalid = false;
    includeLogs.checked = false;

    const details = () => ({
        summary: summary.value.trim(),
        message: description.value.trim(),
        replyTo: reply.value.trim(),
        includeLogs: includeLogs.checked,
    });
    const detailsKey = (draft = details()) =>
        JSON.stringify([draft, draft.includeLogs ? preview?.text : undefined]);

    function getAttempt(key) {
        if (!attempts.has(key)) {
            attempts.set(key, {reportId: crypto.randomUUID(), firstAttempt: undefined});
        }
        return attempts.get(key);
    }

    function render() {
        clearTimeout(refreshTimer);
        const busy = preparing || Boolean(active);
        const now = Date.now();
        const attempt = attempts.get(detailsKey());
        const validUntil = (attempt?.firstAttempt ?? Infinity) + retryWindow;
        const expired = validUntil <= now;
        const duplicate = attempt?.duplicate?.until > now ? attempt.duplicate : undefined;
        const retryAt = Math.max(cooldownUntil, duplicate?.until ?? 0);
        const coolingDown = retryAt > now;
        const blockingError = expired
            ? 'The previous delivery outcome is unknown. Its 23-hour retry window has ended.'
            : (attempt?.conflict ?? duplicate?.message ?? requestError);
        const retryTime = new Date(retryAt);
        status.textContent = busy
            ? (active?.cancelling ? 'Cancelling if the request has not been sent…' : 'Preparing and sending your report…')
            : submitted
                ? 'Your report was submitted.'
                : coolingDown && !expired
                    ? `Retry is available after ${retryTime.toLocaleString([], {dateStyle: 'medium', timeStyle: 'medium'})}.`
                    : '';
        error.textContent = blockingError;
        fields.disabled = busy || submitted;
        close.disabled = busy;
        cancel.hidden = !busy;
        cancel.disabled = !active || active.cancelling;
        send.hidden = submitted;
        send.disabled = busy || expired || coolingDown || Boolean(attempt?.conflict)
            || (includeLogs.checked && (!preview || previewInvalid));
        send.textContent = attempt?.firstAttempt === undefined ? 'Submit report' : 'Retry report';
        fallback.hidden = busy || !(showFallback || expired || duplicate || attempt?.conflict);
        copyLogs.hidden = !includeLogs.checked || !preview;
        separateReport.hidden = !attempt?.conflict || expired;
        const nextUpdate = Math.min(
            duplicate?.until ?? Infinity,
            cooldownUntil > now ? cooldownUntil : Infinity,
            validUntil > now ? validUntil : Infinity,
        );
        if (dialog.open && Number.isFinite(nextUpdate)) {
            refreshTimer = setTimeout(render, Math.min(nextUpdate - now, 2_147_483_647));
        }
    }

    async function updatePreview() {
        const generation = ++previewRequest;
        preview = undefined;
        previewInvalid = false;
        previewBox.hidden = !includeLogs.checked;
        previewText.hidden = true;
        previewText.textContent = '';
        previewError.textContent = '';
        reloadPreview.hidden = true;
        manualCopy.hidden = true;
        copyStatus.textContent = '';
        if (!includeLogs.checked) {
            loadingPreview = false;
            render();
            return;
        }
        loadingPreview = true;
        previewError.textContent = 'Preparing diagnostics from this machine…';
        render();
        try {
            const result = await request(endpoint + '/diagnostics');
            if (generation !== previewRequest) return;
            preview = result;
            previewText.textContent = result.text;
            previewText.hidden = false;
            previewError.textContent = '';
        } catch {
            if (generation !== previewRequest) return;
            previewError.textContent = 'Diagnostics are unavailable. Try again or turn off diagnostics to send your description.';
            reloadPreview.hidden = false;
        } finally {
            if (generation === previewRequest) {
                loadingPreview = false;
                render();
            }
        }
    }

    async function submit(event) {
        event.preventDefault();
        render();
        if (send.disabled || send.hidden) return;
        const draft = details();
        showFallback = false;
        manualCopy.hidden = true;
        copyStatus.textContent = '';
        requestError = '';
        if (!draft.message) {
            requestError = 'Enter a description.';
            showFallback = true;
            render();
            description.focus();
            return;
        }
        const key = detailsKey(draft);
        const attempt = getAttempt(key);
        const firstAttempt = Date.now();
        const previousAttempt = attempt.firstAttempt;
        preparing = true;
        render();
        try {
            let result = await request(endpoint, {
                ...draft,
                reportId: attempt.reportId,
                ...(draft.includeLogs ? {previewId: preview.previewId} : {}),
            });
            if (result.state === 'running') {
                attempt.firstAttempt ??= firstAttempt;
                active = {id: result.attemptId, cancelling: false};
                preparing = false;
                render();
                cancel.focus();
                while (result.state === 'running') {
                    await new Promise(resolve => setTimeout(resolve, 300));
                    result = await request(endpoint + '/status/' + active.id);
                }
            }
            if (result.state === 'submitted') {
                submitted = true;
                attempts.delete(key);
                showFallback = false;
            } else if (result.state === 'cancelled') {
                attempt.firstAttempt = previousAttempt;
                requestError = 'Submission cancelled. You can try again when ready.';
                showFallback = true;
            } else {
                requestError = result.message;
                showFallback = true;
                if (result.error === 'report_id_conflict') attempt.conflict = result.message;
                if (result.error === 'preview_unavailable') {
                    previewInvalid = true;
                    reloadPreview.hidden = false;
                }
                if (result.retryAfterSeconds > 0) {
                    const deadline = Math.min(Date.now() + 1000 * result.retryAfterSeconds, 8.64e15);
                    if (sharedCooldownErrors.has(result.error)) {
                        cooldownUntil = Math.max(cooldownUntil, deadline);
                    } else if (result.error === 'duplicate_report') {
                        attempt.duplicate = {until: deadline, message: result.message};
                    }
                }
            }
        } catch (failure) {
            if (failure?.status >= 400 && failure.status < 500) {
                requestError = failure.message;
                if (active) {
                    if (!/[.!?]$/.test(requestError)) requestError += '.';
                    requestError += ' The report outcome is unknown. Retry with the same details to check whether it was received.';
                }
            } else {
                attempt.firstAttempt ??= firstAttempt;
                requestError = 'The dashboard lost the submission response. Retry with the same details to check whether the report was received.';
            }
            showFallback = true;
        } finally {
            preparing = false;
            active = undefined;
            render();
            (submitted ? close : showFallback ? error : send).focus();
        }
    }

    async function copy(text) {
        manualCopy.hidden = true;
        if (navigator.clipboard?.writeText) {
            try {
                await navigator.clipboard.writeText(text);
                copyStatus.textContent = 'Copied.';
                return;
            } catch {
                // Older webviews may reject async clipboard writes.
            }
        }
        manualCopy.value = text;
        manualCopy.hidden = false;
        manualCopy.focus();
        manualCopy.select();
        if (document.execCommand?.('copy')) {
            manualCopy.hidden = true;
            copyStatus.textContent = 'Copied.';
        } else {
            copyStatus.textContent = 'Copy the selected text.';
        }
    }

    byId('report-issue').onclick = () => {
        if (submitted) {
            form.reset();
            submitted = false;
            preview = undefined;
            previewBox.hidden = true;
            requestError = '';
        }
        manualCopy.hidden = true;
        copyStatus.textContent = '';
        dialog.showModal();
        render();
    };
    close.onclick = () => dialog.close();
    dialog.addEventListener('cancel', event => {
        if (preparing || active) event.preventDefault();
    });
    dialog.addEventListener('close', () => clearTimeout(refreshTimer));
    form.addEventListener('input', () => {
        requestError = '';
        manualCopy.hidden = true;
        copyStatus.textContent = '';
        render();
    });
    form.addEventListener('submit', submit);
    includeLogs.onchange = updatePreview;
    reloadPreview.onclick = () => {
        if (!loadingPreview) void updatePreview();
    };
    cancel.onclick = async () => {
        if (!active || active.cancelling) return;
        const attempt = active;
        attempt.cancelling = true;
        render();
        try {
            await request(endpoint + '/cancel', {attemptId: attempt.id});
        } catch {
            if (active !== attempt) return;
            attempt.cancelling = false;
            requestError = 'Cancellation could not be requested. Try cancelling again.';
            render();
        }
    };
    window.addEventListener('pagehide', () => {
        if (active) {
            void request(endpoint + '/cancel', {attemptId: active.id}, {keepalive: true})
                .catch(() => console.warn('Vardr could not request report cancellation while closing the page.'));
        }
    });
    copyReport.onclick = () => {
        const draft = details();
        const {reportId} = getAttempt(detailsKey(draft));
        const lines = [
            `Project: ${metadata.project}`,
            `Version: ${metadata.appVersion}`,
            `OS: ${metadata.os}`,
            `Report ID: ${reportId}`,
        ];
        if (draft.summary) lines.push(`Summary: ${draft.summary}`);
        void copy([...lines, '', draft.message].join('\n'));
    };
    copyLogs.onclick = () => {
        if (includeLogs.checked && preview) void copy(preview.text);
    };
    separateReport.onclick = () => {
        attempts.delete(detailsKey());
        requestError = '';
        render();
        send.focus();
    };
    // Whether closing the page would lose something the user entered and has not sent.
    return {hasDraft: () => !submitted && Object.values(details()).some(Boolean)};
}
