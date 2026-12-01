function createRendererBoundary(appUrl, development) {
  const expected = new URL(appUrl);

  function isTrustedDocument(url) {
    if (!URL.canParse(url)) return false;
    const actual = new URL(url);
    if (development) return actual.protocol === expected.protocol && actual.origin === expected.origin;
    actual.hash = '';
    return actual.href === expected.href;
  }

  return {
    requireSender(event, contents) {
      const frame = event.senderFrame;
      if (!contents || event.sender !== contents || !frame || frame !== contents.mainFrame || !isTrustedDocument(frame.url)) {
        throw new Error('Invalid native request origin');
      }
    },
    guardNavigation(contents) {
      contents.setWindowOpenHandler(() => ({ action: 'deny' }));
      contents.on('will-navigate', event => event.preventDefault());
      contents.on('will-redirect', event => {
        if (!isTrustedDocument(event.url)) event.preventDefault();
      });
    },
  };
}

module.exports = { createRendererBoundary };
