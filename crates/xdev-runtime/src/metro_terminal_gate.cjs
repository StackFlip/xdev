'use strict';

// Lets `xdev run:ios` start Metro while the app installs. Until xdev releases the gate, output is
// held back and the terminal is neither read nor switched to raw mode.
(() => {
    const { XDEV_METRO_GATE_FD: fdText, XDEV_METRO_GATE_LOG: logPath } = process.env;
    // Metro's workers inherit this preload, but must not touch the gate.
    delete process.env.XDEV_METRO_GATE_FD;
    delete process.env.XDEV_METRO_GATE_LOG;
    if (!fdText || !logPath) {
        return;
    }

    const fs = require('fs');
    const net = require('net');
    const tty = require('tty');
    const util = require('util');

    const HELD_BYTES_MAX = 1024 * 1024;
    const held = [];
    const restore = [];
    let heldBytes = 0;
    let open = false;

    // Do not `fstat` this socket. On Node 22 and early Node 24, `fs.realpathSync` then stops early,
    // and a CLI behind a pnpm symlink cannot find its dependencies.
    const gateFd = Number(fdText);
    const log = fs.openSync(logPath, 'a');

    // The log keeps the output readable for xdev however this process ends.
    function hold(stream, chunk, encoding) {
        if (heldBytes > HELD_BYTES_MAX) {
            return;
        }
        let bytes = typeof chunk === 'string' ? Buffer.from(chunk, encoding) : Buffer.from(chunk);
        heldBytes += bytes.length;
        if (heldBytes > HELD_BYTES_MAX) {
            bytes = Buffer.from('\n[xdev: further Metro output during the install was dropped]\n');
        }
        held.push([stream, bytes]);
        fs.writeSync(log, bytes);
    }

    function holdOutput(stream) {
        const { _write, _writev } = stream;
        stream._write = (chunk, encoding, done) => {
            hold(stream, chunk, encoding);
            done();
        };
        stream._writev = undefined;
        restore.push(() => {
            stream._write = _write;
            stream._writev = _writev;
        });
    }

    function holdTerminalInput(stdin) {
        const { setRawMode, _read } = stdin;
        let rawMode = null;
        let reading = false;
        stdin.setRawMode = (mode) => {
            rawMode = Boolean(mode);
            stdin.isRaw = rawMode;
            return stdin;
        };
        stdin._read = () => {
            reading = true;
        };
        restore.push(() => {
            stdin.setRawMode = setRawMode;
            stdin._read = _read;
            if (rawMode !== null) {
                stdin.setRawMode(rawMode);
            }
            if (reading) {
                stdin._read();
            }
        });
    }

    // Node prints uncaught errors straight to the terminal, past the held streams.
    function holdCrash(error) {
        if (process.listenerCount('uncaughtException') === 1) {
            hold(process.stderr, `${util.inspect(error)}\n`, 'utf8');
            process.exit(1);
        }
    }

    function release() {
        if (open) {
            return;
        }
        open = true;
        process.removeListener('uncaughtException', holdCrash);
        for (const undo of restore) {
            undo();
        }
        for (const [stream, bytes] of held) {
            stream.write(bytes);
        }
        held.length = 0;
        fs.ftruncateSync(log);
        fs.closeSync(log);
        // Tells xdev that the output above is printed.
        gate.end('1');
    }

    holdOutput(process.stdout);
    holdOutput(process.stderr);
    if (tty.isatty(0)) {
        holdTerminalInput(process.stdin);
    }
    process.on('uncaughtException', holdCrash);
    process.on('exit', () => {
        // A prompt that was never answered leaves the cursor hidden.
        if (!open && process.stdout.isTTY) {
            hold(process.stdout, '\u001b[?25h', 'utf8');
        }
    });

    const gate = new net.Socket({ fd: gateFd, readable: true, writable: true });
    gate.on('data', release);
    gate.on('error', () => {});
    gate.on('close', () => {
        // xdev is gone, for example after Ctrl-C during the install.
        if (!open) {
            process.kill(process.pid, 'SIGKILL');
        }
    });
    gate.unref();
})();
