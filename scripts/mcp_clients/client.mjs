import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import assert from 'node:assert/strict';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';

const source = readFileSync('crates/mcp/SKILL.md', 'utf8').split('```rul\n')[1].split('```')[0];
const client = new Client({ name: 'rulite-smoke', version: '1.0.0' });
const transport = new StdioClientTransport({ command: resolve(process.argv[2]), args: ['--rows', '8'] });
let negotiated;
transport.setProtocolVersion = v => { negotiated = v; };
try {
  await client.connect(transport);
  assert.ok(
    new Set(['2024-11-05', '2025-03-26', '2025-06-18', '2025-11-25']).has(negotiated),
    `unexpected legacy protocolVersion: ${negotiated}`,
  );
  assert.deepEqual((await client.listTools()).tools.map(t => t.name).sort(), ['rulite.execute', 'rulite.search']);
  for (const error of [false, true]) {
    const text = error ? source.replace('cap 0x0', 'cap 0x1') : source;
    const response = await client.callTool({ name: 'rulite.execute', arguments: {
      op: 'run_rul', arguments: { columns: ['amount'], source: text },
    } });
    assert.equal(response.isError, error);
    if (error) {
      assert.equal(response.structuredContent.code, 'RUL-H001');
      assert.equal(response.structuredContent.message, response.content[0].text);
    } else {
      assert.equal(response.structuredContent.value, 42668);
      assert.deepEqual(JSON.parse(response.content[0].text), response.structuredContent);
    }
  }
  console.log('TypeScript SDK', negotiated, 'PASS');
} finally {
  await client.close();
}
