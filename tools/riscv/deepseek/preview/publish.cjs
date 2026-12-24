// SPDX-License-Identifier: MPL-2.0
// Run in the DSH workspace. Only explicitly named static assets are sent.
const fs = require('node:fs');
const http = require('node:http');
const path = require('node:path');
const {createHash} = require('node:crypto');

function snapshot(names) {
  if (!names.length || names.length > 64 || !/\.html$/i.test(names[0]))
    throw Error('Usage: node publish.cjs PAGE.html [ASSET ...]');
  let total = 0;
  const files = Object.create(null);
  const cwd = fs.realpathSync('.');
  for (const name of names) {
    if (!/\.(html|css|png|jpe?g|webp)$/i.test(name) || name.includes('\\') ||
        name.split('/').some(p => !p || p.startsWith('.')) ||
        fs.realpathSync(name) !== path.join(cwd, name) || name in files)
      throw Error('Expected a unique relative static file within the workspace');
    const fd = fs.openSync(name, fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW | fs.constants.O_NONBLOCK);
    try {
      const before = fs.fstatSync(fd);
      total += before.size;
      if (!before.isFile() || !before.size || total > 3 * 1024 * 1024 - 16384)
        throw Error('Expected nonempty regular files under 3 MiB total');
      const data = Buffer.alloc(before.size);
      let offset = 0;
      while (offset < data.length) {
        const count = fs.readSync(fd, data, offset, data.length - offset);
        if (!count) throw Error('File changed while reading');
        offset += count;
      }
      const after = fs.fstatSync(fd);
      if (before.mtimeMs !== after.mtimeMs || before.size !== after.size)
        throw Error('File changed while reading');
      files[name] = data.toString('base64');
    } finally { fs.closeSync(fd); }
  }
  return Buffer.from(JSON.stringify(files));
}

function main() {
  const data = snapshot(process.argv.slice(2));
  const {port, key} = JSON.parse(fs.readFileSync(process.env.DSH_PREVIEW_TICKET || '/work/home/.preview.json'));
  if (!Number.isInteger(port) || port < 1024 || port > 65535 || !/^[a-f0-9]{64}$/.test(key))
    throw Error('Invalid preview ticket');
  const req = http.request({
    hostname:'127.0.0.1', port, method:'PUT', path:'/publish', timeout:8000,
    headers:{Authorization:'Bearer ' + key, 'Content-Length':data.length}
  }, res => {
    let result = '';
    res.on('data', b => { result += b; });
    res.on('end', () => {
      if (res.statusCode === 200) {
        const meta = JSON.parse(result);
        if (meta.sha256 === createHash('sha256').update(data).digest('hex')) {
          console.log('PUBLISHED', meta.version, meta.sha256);
          return;
        }
      }
      console.error('Preview rejected the snapshot:', res.statusCode);
      process.exitCode = 1;
    });
  });
  req.on('timeout', () => req.destroy(Error('Preview timed out')));
  req.on('error', e => { console.error(e.message); process.exitCode = 1; });
  req.end(data);
}
try { main(); } catch (error) { console.error(error.message); process.exitCode = 1; }
