// Import this before undici, which fails with an unrelated error on older Node.js releases.
const [major = 0, minor = 0] = process.versions.node.split('.').map(Number);
if (!process.versions.bun && (major < 22 || major === 22 && minor < 19)) {
  throw new Error(`Paperplanes needs Node.js 22.19 or newer. This is ${process.version}.`);
}

export {};
