const COMMUNITY_LINKS = Object.freeze({
  issues: 'https://github.com/Undertone0809/Cublet/issues/new/choose',
  x: 'https://x.com/zeewasd',
  github: 'https://github.com/Undertone0809/Cublet',
});

function createCommunityLinks({ shell }) {
  async function openCommunityLink(target) {
    if (typeof target !== 'string' || !Object.prototype.hasOwnProperty.call(COMMUNITY_LINKS, target)) {
      throw new Error('Invalid community link target');
    }
    try {
      await shell.openExternal(COMMUNITY_LINKS[target]);
      return { opened: true };
    } catch {
      return { opened: false };
    }
  }

  return { openCommunityLink };
}

module.exports = { createCommunityLinks, COMMUNITY_LINKS };
