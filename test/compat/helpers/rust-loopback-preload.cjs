'use strict';

// Test-only preload loaded via NODE_OPTIONS=--require.
// Confines server.cjs's `server.listen(port, cb)` to loopback and blocks port 6001.
const net = require('node:net');

const originalListen = net.Server.prototype.listen;
net.Server.prototype.listen = function loopbackListen(port, ...rest) {
  if (typeof port === 'number' || (typeof port === 'string' && /^\d+$/.test(port.trim()))) {
    const numPort = Number(port);
    if (numPort === 6001) throw new Error('Refusing to bind production port 6001 in compat test');
    const args = typeof rest[0] === 'string'
      ? [numPort, rest[0] === '127.0.0.1' || rest[0] === '::1' ? rest[0] : '127.0.0.1', ...rest.slice(1)]
      : [numPort, '127.0.0.1', ...rest];
    return originalListen.apply(this, args);
  }
  if (port && typeof port === 'object' && !port.path && port.fd === undefined && !port.handle) {
    if (Number(port.port) === 6001) throw new Error('Refusing to bind production port 6001 in compat test');
    const host = port.host === '127.0.0.1' || port.host === '::1' ? port.host : '127.0.0.1';
    return originalListen.call(this, { ...port, host }, ...rest);
  }
  return originalListen.call(this, port, ...rest);
};
