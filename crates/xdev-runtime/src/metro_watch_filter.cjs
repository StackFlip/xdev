'use strict';

(() => {
    if (process.platform !== 'linux' || process.env.XDEV_METRO_WATCH_FILTER !== '1') {
        return;
    }

    const GUARD = Symbol.for('xdev.metroWatchFilterInstalled');
    if (globalThis[GUARD]) {
        return;
    }
    globalThis[GUARD] = true;

    const Module = require('module');
    const path = require('path');
    const wrappedExports = new WeakMap();

    const WATCHER_SUFFIXES = [
        '/@expo/metro-file-map/build/Watcher.js',
        '/metro-file-map/src/Watcher.js',
        '/metro-file-map/build/Watcher.js',
    ];

    function toPosix(filePath) {
        const normalized = String(filePath).replace(/\\/g, '/');
        return normalized.length > 1 ? normalized.replace(/\/+$/, '') : normalized;
    }

    function escapeRegex(value) {
        return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    }

    function collectRoots(options) {
        const roots = new Set();
        if (options && typeof options.rootDir === 'string' && options.rootDir.length > 0) {
            roots.add(toPosix(path.resolve(options.rootDir)));
        }
        if (options && Array.isArray(options.roots)) {
            for (const root of options.roots) {
                if (typeof root === 'string' && root.length > 0) {
                    roots.add(toPosix(path.resolve(root)));
                }
            }
        }
        return Array.from(roots);
    }

    function computeRelativeBuildDirs(roots, buildDirAbs) {
        if (!buildDirAbs) {
            return [];
        }
        const relative = [];
        for (const root of roots) {
            const prefix = `${root}/`;
            if (buildDirAbs.startsWith(prefix)) {
                relative.push(buildDirAbs.slice(prefix.length));
            }
        }
        return relative;
    }

    function makeBuildMatcher(buildDirAbs, relBuildDirs) {
        return (filePath) => {
            if (typeof filePath !== 'string' || filePath.length === 0) {
                return false;
            }
            const normalized = toPosix(filePath);
            if (/(?:^|\/)\.xdev(?:\/|$)/.test(normalized)) {
                return true;
            }
            if (buildDirAbs && (normalized === buildDirAbs || normalized.startsWith(`${buildDirAbs}/`))) {
                return true;
            }
            for (const rel of relBuildDirs) {
                if (normalized === rel || normalized.startsWith(`${rel}/`)) {
                    return true;
                }
            }
            return false;
        };
    }

    function buildIgnorePattern(existing, roots, buildDirAbs, relBuildDirs) {
        const parts = ['(?:^|/)\\.xdev(?:/|$)'];
        if (buildDirAbs) {
            parts.push(`^${escapeRegex(buildDirAbs)}(?:/|$)`);
        }
        for (const rel of relBuildDirs) {
            parts.push(`^${escapeRegex(rel)}(?:/|$)`);
        }
        const skipDirs =
            process.env.XDEV_WATCH_NODE_MODULES === '1'
                ? '\\.git|\\.hg|\\.cxx'
                : 'node_modules|\\.git|\\.hg|\\.cxx';
        parts.push(`^(?!/)(?:.+/)?(?:${skipDirs})(?:/|$)`);
        for (const root of roots) {
            parts.push(`^${escapeRegex(root)}/(?:.+/)?(?:${skipDirs})(?:/|$)`);
        }

        let flags = '';
        if (existing instanceof RegExp) {
            parts.unshift(`(?:${existing.source})`);
            flags = existing.flags.replace(/[gy]/g, '');
        }
        return new RegExp(parts.join('|'), flags);
    }

    function filterWatcherOptions(options) {
        if (!options || typeof options !== 'object') {
            return options;
        }
        const roots = collectRoots(options);
        const buildDirRaw = process.env.XDEV_METRO_BUILD_DIR;
        const buildDirAbs =
            typeof buildDirRaw === 'string' && buildDirRaw.length > 0
                ? toPosix(path.resolve(buildDirRaw))
                : '';
        const relBuildDirs = computeRelativeBuildDirs(roots, buildDirAbs);
        const isXdevBuild = makeBuildMatcher(buildDirAbs, relBuildDirs);
        const origIgnoreForCrawl =
            typeof options.ignoreForCrawl === 'function' ? options.ignoreForCrawl : null;

        return {
            ...options,
            ignoreForCrawl: (filePath) =>
                isXdevBuild(filePath) || (origIgnoreForCrawl ? origIgnoreForCrawl(filePath) : false),
            ignorePatternForWatch: buildIgnorePattern(
                options.ignorePatternForWatch,
                roots,
                buildDirAbs,
                relBuildDirs
            ),
        };
    }

    function wrapWatcherModule(exported) {
        if (!exported || typeof exported !== 'object' || typeof exported.Watcher !== 'function') {
            return exported;
        }
        const existing = wrappedExports.get(exported);
        if (existing) {
            return existing;
        }
        const OrigWatcher = exported.Watcher;
        class XdevFilteredWatcher extends OrigWatcher {
            constructor(options) {
                super(filterWatcherOptions(options));
            }
        }
        const wrapper = {};
        if (Object.prototype.hasOwnProperty.call(exported, '__esModule')) {
            Object.defineProperty(wrapper, '__esModule', {
                value: Boolean(exported.__esModule),
                enumerable: false,
                configurable: true,
            });
        }
        for (const key of Object.keys(exported)) {
            if (key === 'Watcher') {
                Object.defineProperty(wrapper, key, {
                    value: XdevFilteredWatcher,
                    enumerable: true,
                    configurable: true,
                    writable: true,
                });
            } else {
                Object.defineProperty(wrapper, key, {
                    enumerable: true,
                    configurable: true,
                    get() {
                        return exported[key];
                    },
                });
            }
        }
        wrappedExports.set(exported, wrapper);
        return wrapper;
    }

    const origLoad = Module._load;
    Module._load = function xdevMetroWatchLoad(request, parent, isMain) {
        const exported = origLoad.apply(this, arguments);
        let resolved = null;
        try {
            resolved = Module._resolveFilename(request, parent, isMain);
        } catch {
            return exported;
        }
        if (typeof resolved !== 'string') {
            return exported;
        }
        const normalized = resolved.replace(/\\/g, '/');
        if (WATCHER_SUFFIXES.some((suffix) => normalized.endsWith(suffix))) {
            return wrapWatcherModule(exported);
        }
        return exported;
    };
})();
