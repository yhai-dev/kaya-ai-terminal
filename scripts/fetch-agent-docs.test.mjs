import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { htmlToMd, inlineMd, resolveProxy } from './fetch-agent-docs.mjs';

test('inlineMd 保留行内 code 与正文中被实体转义的 <placeholder>', () => {
  const input =
    'Use <code>&lt;item&gt;</code>, <a href="/docs"><code>/swarm &lt;objective&gt;</code></a>, ' +
    '<strong>&lt;bold-arg&gt;</strong>, and prose &lt;placeholder&gt; (plus &#60;dec&#62; / &#x3C;hex&#x3E;). ' +
    '<span>real tag stripped</span>';
  assert.equal(
    inlineMd(input),
    'Use `<item>`, `/swarm <objective>`, **<bold-arg>**, and prose <placeholder> (plus <dec> / <hex>). real tag stripped',
  );
});

test('inlineMd 剥除行内 code 内部的高亮 span 标签同时保留实体占位符', () => {
  const highlighted =
    '<code><span class="token">/add-dir</span> <span class="token">[&lt;path&gt;]</span></code>';
  assert.equal(inlineMd(highlighted), '`/add-dir [<path>]`');
});

test('htmlToMd 保留段落、表格、列表、标题与块外裸 code 中的实体转义占位符', () => {
  const html = [
    '<html><body>',
    '<nav>Skip navigation &lt;ignored&gt;</nav>',
    '<main class="main">',
    '<h1>Usage of <code>&lt;tool&gt;</code> <a class="header-anchor" href="#usage">#</a></h1>',
    '<p>The template must contain the <code>&lt;item&gt;</code> placeholder, and the prompt is wrapped in a <code>&lt;cron-job&gt;</code> envelope with prose &lt;envelope&gt;.</p>',
    '<table><thead><tr><th>Command</th><th>Description</th></tr></thead><tbody>',
    '<tr><td><code>/swarm &lt;objective&gt;</code></td><td>Send <code>&lt;objective&gt;</code> or <code>&lt;a&gt; | &lt;b&gt;</code> as prompt &lt;note&gt;.</td></tr>',
    '<tr><td><code>/add-dir [&lt;path&gt;]</code></td><td>Pass optional &lt;path&gt;.</td></tr>',
    '</tbody></table>',
    '<ul><li><p>Item with <code>/&lt;name&gt;</code> and &lt;item-prose&gt;.</p></li><li>Item with block:<pre><code>&lt;nested-pre&gt;</code></pre></li></ul>',
    '<blockquote><p>Quoted <code>&lt;quoted-code&gt;</code> and &lt;quoted-prose&gt;.</p><div>Bare <code>&lt;bare-code&gt;</code> and <a href="/ref">link &lt;ref-prose&gt;</a></div></blockquote>',
    '<div class="language-xml"><span class="lang">xml</span><pre><code>&lt;cron-job id="1"&gt;ok&lt;/cron-job&gt;</code></pre></div>',
    '</main></body></html>',
  ].join('');

  const md = htmlToMd(html);
  assert.equal(
    md,
    [
      '# Usage of `<tool>`',
      '',
      'The template must contain the `<item>` placeholder, and the prompt is wrapped in a `<cron-job>` envelope with prose <envelope>.',
      '',
      '| Command | Description |',
      '| --- | --- |',
      '| `/swarm <objective>` | Send `<objective>` or `<a> \\| <b>` as prompt <note>. |',
      '| `/add-dir [<path>]` | Pass optional <path>. |',
      '',
      '- Item with `/<name>` and <item-prose>.',
      '- Item with block:',
      '',
      '```',
      '<nested-pre>',
      '```',
      '',
      'Quoted `<quoted-code>` and <quoted-prose>.',
      '',
      'Bare `<bare-code>` and link <ref-prose>',
      '',
      '```xml',
      '<cron-job id="1">ok</cron-job>',
      '```',
    ].join('\n'),
  );
});

test('resolveProxy 默认不启用硬编码代理，并按优先级解析显式代理环境变量', () => {
  assert.equal(resolveProxy({}), null);
  assert.equal(resolveProxy({ HTTPS_PROXY: '   ', http_proxy: '' }), null);
  assert.equal(
    resolveProxy({ http_proxy: 'http://proxy-http-lower:8080' }),
    'http://proxy-http-lower:8080',
  );
  assert.equal(
    resolveProxy({
      HTTP_PROXY: 'http://proxy-http:8080',
      http_proxy: 'http://proxy-http-lower:8080',
    }),
    'http://proxy-http:8080',
  );
  assert.equal(
    resolveProxy({
      https_proxy: 'http://proxy-https-lower:8080',
      HTTP_PROXY: 'http://proxy-http:8080',
    }),
    'http://proxy-https-lower:8080',
  );
  assert.equal(
    resolveProxy({
      HTTPS_PROXY: '  http://proxy-https:8080  ',
      https_proxy: 'http://proxy-https-lower:8080',
    }),
    'http://proxy-https:8080',
  );
  assert.equal(
    resolveProxy({
      HTTPS_PROXY: '   ',
      HTTP_PROXY: 'http://proxy-http:8080',
    }),
    'http://proxy-http:8080',
  );
  assert.equal(
    resolveProxy({
      KAYA_FETCH_PROXY: '  http://override:9000  ',
      HTTPS_PROXY: 'http://proxy-https:8080',
    }),
    'http://override:9000',
  );
  for (const disable of ['', '   ', 'direct', 'DIRECT', ' none ']) {
    assert.equal(
      resolveProxy({
        KAYA_FETCH_PROXY: disable,
        HTTPS_PROXY: 'http://proxy-https:8080',
      }),
      null,
      `KAYA_FETCH_PROXY=${JSON.stringify(disable)} 应禁用代理`,
    );
  }
});

test('直接作为 CLI 执行时仍正常运行入口参数校验(导入不触发 main)', () => {
  const scriptPath = fileURLToPath(new URL('./fetch-agent-docs.mjs', import.meta.url));
  const res = spawnSync(process.execPath, [scriptPath, '--agent', 'nonexistent-agent'], {
    encoding: 'utf8',
    timeout: 5000,
  });
  assert.equal(res.status, 2);
  assert.match(res.stderr, /未知 agent: nonexistent-agent/);
});
