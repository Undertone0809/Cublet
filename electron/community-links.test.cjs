const { test } = require('node:test');
const assert = require('node:assert/strict');
const { createCommunityLinks, COMMUNITY_LINKS } = require('./community-links.cjs');

test('community links open only the three frozen external destinations', async () => {
  const expected = {
    issues: 'https://github.com/Undertone0809/Cublet/issues/new/choose',
    x: 'https://x.com/zeewasd',
    github: 'https://github.com/Undertone0809/Cublet',
  };
  assert.equal(Object.isFrozen(COMMUNITY_LINKS), true);
  assert.deepEqual(COMMUNITY_LINKS, expected);

  const opened = [];
  const { openCommunityLink } = createCommunityLinks({
    shell: { openExternal: async (url) => opened.push(url) },
  });
  for (const target of Object.keys(expected)) {
    assert.deepEqual(await openCommunityLink(target), { opened: true });
  }
  assert.deepEqual(opened, Object.values(expected));
});

test('invalid community link targets are rejected before calling the shell', async () => {
  const opened = [];
  const { openCommunityLink } = createCommunityLinks({
    shell: { openExternal: async (url) => opened.push(url) },
  });
  for (const target of ['https://evil.example', 'file:///etc/passwd', 'toString', '__proto__', '', null, 123]) {
    await assert.rejects(openCommunityLink(target), { message: 'Invalid community link target' });
  }
  assert.deepEqual(opened, []);
});

test('a rejected or thrown shell launch reports opened false', async () => {
  const rejectLaunch = async () => { throw new Error('Unavailable'); };
  const throwOnLaunch = () => { throw new Error('Unavailable'); };
  for (const openExternal of [rejectLaunch, throwOnLaunch]) {
    const { openCommunityLink } = createCommunityLinks({ shell: { openExternal } });
    assert.deepEqual(await openCommunityLink('issues'), { opened: false });
  }
});
