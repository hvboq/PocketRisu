'use strict';

// Test-only loopback confinement, loaded into spawned Node servers via
// NODE_OPTIONS=--require. Ensures throwaway compat test servers only bind on
// loopback (127.0.0.1 / ::1) and never touch production port 6001.
const net = require('node:net');

const LOOPBACK_HOSTS = new Set(['127.0.0.1', '::1', 'localhost']);
const FORBIDDEN_PORT = 6001;

function isLoopbackHost(host) {
  return typeof host === 'string' && LOOPBACK_HOSTS.has(host.toLowerCase());
}

function assertSafePort(port) {
  const numeric = typeof port === 'number' ? port : Number(port);
  if (numeric === FORBIDDEN_PORT) {
    throw new Error(`Refusing to bind forbidden production port ${FORBIDDEN_PORT} in compat test`);
  }
}

function isNumericPort(value) {
  if (typeof value === 'number') {
    return Number.isFinite(value) && value >= 0;
  }
  if (typeof value === 'string') {
    const trimmed = value.trim();
    return trimmed.length > 0 && /^\d+$/.test(trimmed);
  }
  return false;
}

const originalListen = net.Server.prototype.listen;

net.Server.prototype.listen = function confinedListen(...args) {
  let rewritten = args;
  let enforcesTcpLoopback = false;

  if (args.length === 0) {
    rewritten = [{ port: 0, host: '127.0.0.1' }];
    enforcesTcpLoopback = true;
  } else if (typeof args[0] === 'function') {
    rewritten = [{ port: 0, host: '127.0.0.1' }, args[0]];
    enforcesTcpLoopback = true;
  } else if (args[0] && typeof args[0] === 'object') {
    const opts = args[0];
    // Preserve Unix socket / named pipe / handle listens untouched.
    if (!opts.path && opts.fd === undefined && !opts.handle) {
      assertSafePort(opts.port);
      const host = isLoopbackHost(opts.host) ? opts.host : '127.0.0.1';
      rewritten = [{ ...opts, host }, ...args.slice(1)];
      enforcesTcpLoopback = true;
    }
  } else if (isNumericPort(args[0])) {
    const port = Number(args[0]);
    assertSafePort(port);
    enforcesTcpLoopback = true;

    const rest = args.slice(1);
    if (rest.length === 0) {
      rewritten = [port, '127.0.0.1'];
    } else if (typeof rest[0] === 'string') {
      const host = isLoopbackHost(rest[0]) ? rest[0] : '127.0.0.1';
      rewritten = [port, host, ...rest.slice(1)];
    } else if (rest[0] === undefined) {
      rewritten = [port, '127.0.0.1', ...rest.slice(1)];
    } else {
      // (port, cb) or (port, backlog, cb)
      rewritten = [port, '127.0.0.1', ...rest];
    }
  }

  if (enforcesTcpLoopback) {
    this.once('listening', () => {
      const addr = this.address();
      if (addr && typeof addr === 'object') {
        if (addr.port === FORBIDDEN_PORT) {
          this.close();
          throw new Error(`Server bound forbidden port ${FORBIDDEN_PORT}`);
        }
        if (!isLoopbackHost(addr.address)) {
          this.close();
          throw new Error(`Server bound non-loopback address ${addr.address}`);
        }
      }
    });
  }

  return originalListen.apply(this, rewritten);
};
