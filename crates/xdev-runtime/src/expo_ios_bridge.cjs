'use strict';

(() => {
    if (process.platform !== 'linux' || !process.env.XDEV_EXPO_SHIM_BIN) {
        return;
    }

    const GUARD = Symbol.for('xdev.expoIosBridgeInstalled');
    if (globalThis[GUARD]) {
        return;
    }
    globalThis[GUARD] = true;

    const Module = require('module');
    const path = require('path');
    const childProcess = require('child_process');

    const USB_UDID_PREFIX = 'xdev-usb:';
    const MAX_SHIM_BUFFER_BYTES = 16 * 1024 * 1024;
    const wrappedExports = new WeakMap();
    const patchedClasses = new WeakSet();

    function runExpoShim(args, { forwardStderrOnSuccess = false } = {}) {
        const shimBin = process.env.XDEV_EXPO_SHIM_BIN;
        if (!shimBin) {
            return Promise.reject(new Error('XDEV_EXPO_SHIM_BIN is not configured'));
        }
        return new Promise((resolve, reject) => {
            const child = childProcess.execFile(
                shimBin,
                ['__expo-shim', ...args],
                { maxBuffer: MAX_SHIM_BUFFER_BYTES },
                (error, stdout, stderr) => {
                    const outText = typeof stdout === 'string' ? stdout : String(stdout || '');
                    const errText = typeof stderr === 'string' ? stderr : String(stderr || '');
                    if (!error) {
                        if (forwardStderrOnSuccess && errText.trim().length > 0) {
                            process.stderr.write(errText.endsWith('\n') ? errText : `${errText}\n`);
                        }
                        resolve({
                            stdout: outText,
                            stderr: errText,
                            output: [outText, errText],
                            status: 0,
                            signal: null,
                            pid: child.pid ?? null,
                        });
                        return;
                    }
                    const status = typeof error.code === 'number' ? error.code : 1;
                    // execFile's default failure message includes every argument, including the link.
                    const detail = args[0] === 'open-url' ? '' : error.message;
                    const err = new Error(errText.trim() || detail || `xdev __expo-shim exited with ${status}`);
                    err.status = status;
                    err.stdout = outText;
                    err.stderr = errText;
                    err.output = [outText, errText];
                    err.signal = error.signal ?? null;
                    err.pid = child.pid ?? null;
                    reject(err);
                }
            );
        });
    }

    function wrapExports(exported, overrides) {
        if (!exported || (typeof exported !== 'object' && typeof exported !== 'function')) {
            return exported;
        }
        const existing = wrappedExports.get(exported);
        if (existing) {
            return existing;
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
            if (Object.prototype.hasOwnProperty.call(overrides, key)) {
                Object.defineProperty(wrapper, key, {
                    value: overrides[key],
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
        for (const key of Object.keys(overrides)) {
            if (!Object.prototype.hasOwnProperty.call(wrapper, key)) {
                Object.defineProperty(wrapper, key, {
                    value: overrides[key],
                    enumerable: true,
                    configurable: true,
                    writable: true,
                });
            }
        }
        wrappedExports.set(exported, wrapper);
        return wrapper;
    }

    function loadExpoErrors(appleDeviceManagerPath) {
        try {
            const errorsPath = path.resolve(path.dirname(appleDeviceManagerPath), '../../../utils/errors.js');
            return require(errorsPath);
        } catch {
            return { CommandError: null, AbortCommandError: null };
        }
    }

    function makeExpoError(errorsMod, code, message) {
        if (errorsMod && typeof errorsMod.CommandError === 'function') {
            return new errorsMod.CommandError(code, message);
        }
        const err = new Error(message);
        err.code = code;
        return err;
    }

    function flattenAvailableDevices(payload, osType) {
        const out = [];
        const groups = payload && typeof payload.devices === 'object' && payload.devices ? payload.devices : {};
        for (const runtime of Object.keys(groups)) {
            const runtimeSuffix = runtime.split('com.apple.CoreSimulator.SimRuntime.').pop() || '';
            const parts = runtimeSuffix.split('-');
            const devOsType = parts[0] || '';
            const osVersion = parts.slice(1).join('.');
            const list = Array.isArray(groups[runtime]) ? groups[runtime] : [];
            for (const entry of list) {
                if (!entry || entry.isAvailable === false) {
                    continue;
                }
                if (osType && devOsType !== osType) {
                    continue;
                }
                out.push({
                    ...entry,
                    runtime,
                    osVersion,
                    osType: devOsType,
                    windowName: `${entry.name} (${osVersion})`,
                });
            }
        }
        return out;
    }

    function selectDefaultDevice(devices, defaultUdid, deviceHint) {
        if (defaultUdid) {
            const matched = devices.find((d) => d && d.udid === defaultUdid);
            if (matched) {
                return matched;
            }
        }
        const realSims = devices.filter((d) => typeof d.udid === 'string' && !d.udid.startsWith(USB_UDID_PREFIX));
        const usbDevs = devices.filter((d) => typeof d.udid === 'string' && d.udid.startsWith(USB_UDID_PREFIX));
        const hint = (deviceHint || '').trim().toLowerCase();
        if (hint === 'simulator' && realSims.length > 0) {
            return realSims.find((d) => d.state === 'Booted') || realSims[0];
        }
        return realSims.find((d) => d.state === 'Booted') || usbDevs[0] || realSims[0] || devices[0];
    }

    function wrapCommandsTable(exported) {
        const origPrintUsage = exported && exported.printUsage;
        if (typeof origPrintUsage !== 'function') {
            return exported;
        }
        return wrapExports(exported, {
            printUsage: function xdevPrintUsage() {
                const prevDesc = Object.getOwnPropertyDescriptor(process, 'platform');
                Object.defineProperty(process, 'platform', {
                    value: 'darwin',
                    configurable: true,
                    enumerable: prevDesc ? prevDesc.enumerable : true,
                    writable: prevDesc ? prevDesc.writable : false,
                });
                try {
                    return origPrintUsage.apply(this, arguments);
                } finally {
                    if (prevDesc) {
                        Object.defineProperty(process, 'platform', prevDesc);
                    }
                }
            },
        });
    }

    function patchAppleDeviceManager(exported, resolvedPath) {
        const AppleDeviceManager = exported && exported.AppleDeviceManager;
        if (typeof AppleDeviceManager !== 'function' || patchedClasses.has(AppleDeviceManager)) {
            return exported;
        }
        patchedClasses.add(AppleDeviceManager);

        const errorsMod = loadExpoErrors(resolvedPath);
        const origResolveAsync = AppleDeviceManager.resolveAsync;
        const origEnsureExpoGoAsync = AppleDeviceManager.prototype.ensureExpoGoAsync;

        AppleDeviceManager.assertSystemRequirementsAsync = async function xdevAssertSystemRequirementsAsync() {};
        AppleDeviceManager.prototype.activateWindowAsync = async function xdevActivateWindowAsync() {};

        if (typeof origEnsureExpoGoAsync === 'function') {
            AppleDeviceManager.prototype.ensureExpoGoAsync = async function xdevEnsureExpoGoAsync(sdkVersion) {
                if (this.device && typeof this.device.udid === 'string' && this.device.udid.startsWith(USB_UDID_PREFIX)) {
                    return undefined;
                }
                return origEnsureExpoGoAsync.call(this, sdkVersion);
            };
        }

        AppleDeviceManager.prototype.openUrlAsync = async function xdevOpenUrlAsync(url, options = {}) {
            if (typeof url !== 'string' || !/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(url)) {
                return await this.launchApplicationIdAsync(url);
            }
            const args = ['open-url', this.device.udid, url];
            if (options && options.appId) {
                args.push('--app-id', String(options.appId));
            }
            try {
                await runExpoShim(args, { forwardStderrOnSuccess: true });
            } catch (error) {
                if (error && error.status === 194) {
                    throw makeExpoError(
                        errorsMod,
                        'APP_NOT_INSTALLED',
                        `Device ${this.device.name} (${this.device.udid}) has no app to handle this URI`
                    );
                }
                throw error;
            }
        };

        AppleDeviceManager.prototype.launchApplicationIdAsync = async function xdevLaunchApplicationIdAsync(appId) {
            try {
                await runExpoShim(['launch-app', this.device.udid, String(appId)], { forwardStderrOnSuccess: true });
            } catch (error) {
                if (error && error.status === 4) {
                    throw makeExpoError(
                        errorsMod,
                        'APP_NOT_INSTALLED',
                        `Couldn't open iOS app with ID "${appId}" on device "${this.name}".`
                    );
                }
                throw error;
            }
        };

        if (typeof origResolveAsync === 'function') {
            AppleDeviceManager.resolveAsync = async function xdevResolveAsync(opts = {}) {
                const res = await runExpoShim(['list-devices']);
                const payload = JSON.parse(res.stdout);
                const osType = (opts && opts.device && opts.device.osType) || 'iOS';
                const devices = flattenAvailableDevices(payload, osType);
                if (devices.length === 0) {
                    throw makeExpoError(
                        errorsMod,
                        'NO_IOS_DEVICES',
                        "No iOS simulators or connected USB iOS devices found. Run 'xdev devices' or 'xdev sim list' to check available targets."
                    );
                }
                if (opts && opts.shouldPrompt) {
                    const promptMod = origLoad.call(
                        Module,
                        path.join(path.dirname(resolvedPath), 'promptAppleDevice.js'),
                        module,
                        false
                    );
                    if (promptMod && typeof promptMod.promptAppleDeviceAsync === 'function') {
                        const selected = await promptMod.promptAppleDeviceAsync(devices, osType);
                        if (!selected) {
                            if (errorsMod && typeof errorsMod.AbortCommandError === 'function') {
                                throw new errorsMod.AbortCommandError();
                            }
                            throw new Error('Device selection cancelled.');
                        }
                        return await origResolveAsync.call(this, { device: selected, shouldPrompt: false });
                    }
                    return await origResolveAsync.call(this, opts);
                }
                if (opts && opts.device && opts.device.udid) {
                    return await origResolveAsync.call(this, opts);
                }
                const chosen = selectDefaultDevice(devices, payload.defaultUdid, process.env.XDEV_EXPO_SHIM_DEVICE);
                return await origResolveAsync.call(this, { device: chosen, shouldPrompt: false });
            };
        }

        return exported;
    }

    const origLoad = Module._load;
    Module._load = function xdevExpoModuleLoad(request, parent, isMain) {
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

        if (normalized.endsWith('/start/interface/commandsTable.js')) {
            return wrapCommandsTable(exported);
        }
        if (normalized.endsWith('/start/platforms/ios/assertSystemRequirements.js')) {
            return wrapExports(exported, {
                assertSystemRequirementsAsync: async function xdevAssertSystemRequirementsAsync() {},
            });
        }
        if (normalized.endsWith('/start/platforms/ios/ensureSimulatorAppRunning.js')) {
            return wrapExports(exported, {
                ensureSimulatorAppRunningAsync: async function xdevEnsureSimulatorAppRunningAsync() {},
            });
        }
        if (normalized.endsWith('/start/platforms/ios/xcrun.js')) {
            const origXcrunAsync = exported && exported.xcrunAsync;
            return wrapExports(exported, {
                xcrunAsync: async function xdevXcrunAsync(args, options) {
                    const cleanArgs = Array.isArray(args) ? args.filter(Boolean) : [];
                    if (cleanArgs[0] === 'simctl') {
                        return await runExpoShim(['simctl', ...cleanArgs.slice(1)]);
                    }
                    if (typeof origXcrunAsync === 'function') {
                        return await origXcrunAsync.call(this, args, options);
                    }
                    throw new Error('xcrun is unavailable on Linux');
                },
            });
        }
        if (normalized.endsWith('/start/platforms/ios/AppleDeviceManager.js')) {
            return patchAppleDeviceManager(exported, normalized);
        }

        return exported;
    };
})();
