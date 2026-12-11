const fs = require('node:fs');
const path = require('node:path');

function connectionDetails(command, locale = 'zh') {
  if (!path.isAbsolute(command)) throw new Error('Cublet Cleaner command must be absolute');
  fs.accessSync(command, fs.constants.X_OK);
  const name = 'cublet-cleaner';
  const transport = 'stdio';
  const args = ['--mcp', '--allow-cleanup'];
  const settings = [
    `name: ${name}`,
    `transport: ${transport}`,
    `command: ${JSON.stringify(command)}`,
    `args: ${JSON.stringify(args)}`,
  ].join('\n');
  const prompt = locale === 'en'
    ? `Add Cublet Cleaner to your client's MCP settings. If cublet-cleaner is already configured, update its args to match (if the existing entry intentionally omits --allow-cleanup for read-only mode, ask me before enabling cleanup).\n\n${settings}\n\nCheck that storage_status, scan, cleanup_preview, and search_applications are available. Run cleanup only when I authorize it.`
    : `请在当前客户端的 MCP 设置中接入 Cublet Cleaner。如果已有 cublet-cleaner 配置，请将 args 更新为以上配置（若原配置刻意省略了 --allow-cleanup 以保持只读模式，开启清理前请先向我确认）。\n\n${settings}\n\n确认 storage_status、scan、cleanup_preview 和 search_applications 可用。只有我授权时才执行清理。`;
  return { name, transport, command, args, prompt };
}

module.exports = { connectionDetails };
