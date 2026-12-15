// EOF lets codex-core finish its queued disk writes before the app exits.
function drainCore(child, { timeoutMs = 2500, killGraceMs = 250 } = {}) {
  if (!child?.stdin || child.exitCode != null || child.signalCode != null) return Promise.resolve();
  return new Promise(resolve => {
    let timer;
    function finish() {
      clearTimeout(timer);
      child.off('exit', finish);
      child.off('close', finish);
      resolve();
    }
    function signal(name) {
      // An exit can race the timeout. A failed signal mustn't block quitting.
      console.warn('[codex-core] Shutdown timed out, sending', name);
      try { child.kill(name); } catch {}
    }
    child.once('exit', finish);
    child.once('close', finish);
    timer = setTimeout(() => {
      // ChildProcess.killed means a signal was sent, even if it was ignored.
      timer = setTimeout(() => {
        signal('SIGKILL');
        finish();
      }, killGraceMs);
      signal('SIGTERM');
    }, timeoutMs);
    try { child.stdin.end(); } catch { /* still wait for exit or escalation */ }
  });
}

function createCoreShutdown({ getCore, waitForMutations, checkpoint, rejectPending, quit }) {
  let quitting = false;
  let drained = false;
  let drain;
  let attempt = 0;

  function close() {
    attempt += 1;
    if (!drain) {
      drain = drainCore(getCore()).then(() => { drained = true; });
      rejectPending(new Error('Electron application is shutting down'));
    }
    return drain;
  }

  return {
    get quitting() { return quitting; },
    get draining() { return Boolean(drain); },
    close,
    resumeAfterUpdateError() {
      if (!drain || quitting) return;
      const failed = attempt;
      void drain.then(() => {
        // A retry can already be waiting for the same process to exit.
        if (quitting || attempt !== failed) return;
        drain = undefined;
        drained = false;
      });
    },
    beforeQuit(event) {
      // A prepared updater must be able to perform its native quit in one pass.
      if (drained) { quitting = true; return; }
      event.preventDefault();
      if (quitting) return;
      quitting = true;
      void Promise.resolve().then(waitForMutations).catch(() => {})
        .then(() => drain || checkpoint()).catch(() => {})
        .then(close).then(quit);
    },
  };
}

module.exports = { createCoreShutdown, drainCore };
