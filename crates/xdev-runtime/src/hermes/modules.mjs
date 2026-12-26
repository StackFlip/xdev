// On composition, record the CommonJS requests that actually ran, including lazy
// requires. On lookup, resolve them again from their parents (pnpm links can move).
import module from 'node:module';
import fs from 'node:fs';
import {createHash} from 'node:crypto';
import {fileURLToPath} from 'node:url';

const recording = import.meta.url.startsWith('data:');
const files = new Map();
const requests = [];
const hash = createHash('sha256');
const limit = 4096;

function add(path) {
  if (!files.has(path)) {
    if (files.size >= limit || fs.statSync(path).size > 16 * 1024 * 1024) throw Error();
    files.set(path, files.size);
    hash.update(JSON.stringify(path));
    hash.update(createHash('sha256').update(fs.readFileSync(path)).digest());
  }
  hash.update(JSON.stringify([files.get(path)]));
}

function report() {
  const trace = JSON.stringify([hash.digest('hex'), requests]);
  if (trace.length <= 65536) fs.writeSync(1, trace);
}

if (!process.env.NODE_OPTIONS && module.registerHooks) {
  if (recording) {
    let valid = true;
    module.registerHooks({
      resolve(name, context, next) {
        let result;
        try {
          result = next(name, context);
        } catch (error) {
          // An optional dependency could appear on the next build.
          valid = false;
          throw error;
        }
        if (valid && !module.isBuiltin(name)) {
          try {
            if (result.format === 'module') throw Error();
            if (!context.parentURL) {
              const path = fileURLToPath(result.url);
              if (!files.has(path)) add(path);
            } else {
              const parent = files.get(fileURLToPath(context.parentURL));
              if (parent === undefined || requests.length >= limit) throw Error();
              requests.push([parent, name]);
              add(fileURLToPath(result.url));
            }
          } catch {
            valid = false;
          }
        }
        return result;
      },
    });
    process.on('exit', () => {
      if (valid && files.size) {
        try { report(); } catch { /* A missing trace disables storage. */ }
      }
    });
  } else {
    add(fs.realpathSync(process.argv[1]));
    const paths = [...files.keys()];
    for (const [parent, name] of JSON.parse(process.argv[2])[1]) {
      const path = module.createRequire(paths[parent]).resolve(name);
      if (!files.has(path)) paths.push(path);
      requests.push([parent, name]);
      add(path);
    }
    report();
  }
}
