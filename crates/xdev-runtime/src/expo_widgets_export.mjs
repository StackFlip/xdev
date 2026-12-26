// Runs Expo's bundler for the JavaScript that `expo-widgets` loads inside a widget extension.
//
// The package's own scripts may write to `node_modules/expo-widgets/bundle/build`. xdev never
// changes `node_modules`, so this script does the same work with every output in its own directory.
//
//   bundle          <package> <project> <output>
//   layout-registry <package> <project> <output> <config.json>...

import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import { createRequire } from 'node:module';
import path from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

const [, , mode, packageDir, projectRoot, output, ...configPaths] = process.argv;
const stageDir = path.dirname(fs.realpathSync(fileURLToPath(import.meta.url)));
const packageRequire = createRequire(path.join(packageDir, 'package.json'));

function exportEmbed({ entry, bundle, metroConfig }) {
  const result = spawnSync(
    process.execPath,
    [
      packageRequire.resolve('expo/bin/cli'),
      'export:embed',
      '--platform',
      'ios',
      '--bundle-output',
      bundle,
      '--entry-file',
      entry,
      '--dev',
      'false',
      '--skip-server',
    ],
    {
      cwd: projectRoot,
      stdio: 'inherit',
      env: { ...process.env, EXPO_OVERRIDE_METRO_CONFIG: metroConfig },
    }
  );
  if (result.error) {
    throw result.error;
  }
  if (result.status !== 0) {
    throw new Error(`expo export:embed failed with status ${result.status ?? result.signal}`);
  }
}

function readExpectedWidgets() {
  return configPaths
    .flatMap((file) => JSON.parse(fs.readFileSync(file, 'utf8')).widgets ?? [])
    .filter((widget) => widget?.initialLayout != null)
    .map((widget) => ({ ...widget, file: path.resolve(projectRoot, widget.initialLayout) }));
}

function captureLayouts(expected) {
  const entry = path.join(stageDir, 'layout-registry-entry.js');
  const metroConfig = path.join(stageDir, 'layout-registry.metro.config.cjs');
  const bundle = path.join(stageDir, 'layout-registry.bundle');
  // Imports run in order, so the layouts have registered themselves before the registry is read.
  fs.writeFileSync(
    entry,
    [
      "import { __expoWidgetsGetLayoutRegistry } from 'expo-widgets';",
      ...expected.map((widget) => `import ${JSON.stringify(widget.file)};`),
      'globalThis.__expoWidgetsLayoutRegistry = __expoWidgetsGetLayoutRegistry();',
      '',
    ].join('\n')
  );
  // Metro only bundles files below its watched folders.
  const upstream = JSON.stringify(path.join(packageDir, 'layout-registry.metro.config.js'));
  fs.writeFileSync(
    metroConfig,
    `const config = require(${upstream});\n` +
      'module.exports = { ...config, watchFolders: [...config.watchFolders, __dirname] };\n'
  );
  exportEmbed({ entry, bundle, metroConfig });
  vm.runInThisContext(fs.readFileSync(bundle, 'utf8'), { filename: bundle });
  return globalThis.__expoWidgetsLayoutRegistry?.widgets ?? {};
}

function buildRegistry() {
  const expected = readExpectedWidgets();
  const captured = expected.length > 0 ? captureLayouts(expected) : {};
  const widgets = {};
  for (const { name, initialLayout } of expected) {
    const { layout, initialProps } = captured[name] ?? {};
    if (typeof layout !== 'string' || layout.length === 0) {
      throw new Error(
        `Expected ${JSON.stringify(initialLayout)} to register ${JSON.stringify(name)} with createWidget.`
      );
    }
    widgets[name] = initialProps == null ? { layout } : { layout, initialProps };
  }
  const unexpected = Object.keys(captured).find((name) => !Object.hasOwn(widgets, name));
  if (unexpected !== undefined) {
    throw new Error(
      `Unexpected Expo widget layout registration for ${JSON.stringify(unexpected)}.`
    );
  }
  return { widgets };
}

if (mode === 'bundle') {
  exportEmbed({
    entry: path.join(packageDir, 'bundle', 'index.ts'),
    bundle: output,
    metroConfig: path.join(packageDir, 'metro.config.js'),
  });
} else if (mode === 'layout-registry') {
  fs.writeFileSync(output, `${JSON.stringify(buildRegistry(), null, 2)}\n`);
} else {
  throw new Error(`unknown mode: ${mode}`);
}
