import { describe, expect, it } from 'vitest';
import fs from 'node:fs';
import { generateKeyPairSync, createPublicKey } from 'node:crypto';
import path from 'node:path';
import {
  computeExtensionIdFromSpki,
  createZipBuffer,
  packCrx3Buffer,
  verifyCrx3Buffer,
} from '../scripts/pack-crx3.mjs';

const FIXED_EXTENSION_ID = 'ggajagfongigbcheckdcldgcbbffgenc';

describe('Signed CRX3 Packer', () => {
  it('embeds matching public key in manifest.json and produces verifiable CRX3', () => {
    const root = path.resolve(import.meta.dirname, '..');
    const { privateKey } = generateKeyPairSync('rsa', { modulusLength: 2048 });
    const pem = privateKey.export({ type: 'pkcs8', format: 'pem' });
    const spki = createPublicKey(privateKey).export({ type: 'spki', format: 'der' });
    const testId = computeExtensionIdFromSpki(spki).id;
    const manifest = JSON.parse(fs.readFileSync(path.join(root, 'public/manifest.json'), 'utf8'));
    expect(typeof manifest.key).toBe('string');

    const { id: manifestId } = computeExtensionIdFromSpki(Buffer.from(manifest.key, 'base64'));
    expect(manifestId).toBe(FIXED_EXTENSION_ID);

    const assets = path.join(root, fs.existsSync(path.join(root, 'dist/manifest.json')) ? 'dist' : 'public');
    const zipBytes = createZipBuffer(assets);
    const packed = packCrx3Buffer(zipBytes, pem);
    expect(packed.extensionId).toBe(testId);

    const verified = verifyCrx3Buffer(packed.crx);
    expect(verified.version).toBe(3);
    expect(verified.extensionId).toBe(testId);
    expect(verified.zipLength).toBe(zipBytes.length);
    expect(manifest.default_locale).toBe('zh_CN');
    for (const locale of ['zh_CN', 'en']) {
      const file = '_locales/' + locale + '/messages.json';
      expect(zipBytes.includes(Buffer.from(file))).toBe(true);
      const messages = JSON.parse(fs.readFileSync(path.join(assets, file), 'utf8'));
      for (const [, name] of JSON.stringify(manifest).matchAll(/__MSG_(\w+?)__/g)) {
        expect(messages[name].message.length).toBeGreaterThan(0);
      }
    }

    // Also verify the built pdm-browser.crx artifact on disk
    const signed = path.join(root, 'pdm-browser.crx');
    if (fs.existsSync(signed)) {
      const diskCrx = fs.readFileSync(signed);
      expect(verifyCrx3Buffer(diskCrx).extensionId).toBe(FIXED_EXTENSION_ID);
      expect(diskCrx.includes(Buffer.from('_locales/zh_CN/messages.json'))).toBe(true);
      expect(diskCrx.includes(Buffer.from('_locales/en/messages.json'))).toBe(true);
    }

    // Tampering with 1 byte of ZIP payload MUST fail RSA-SHA256 verification
    const tampered = Buffer.from(packed.crx);
    tampered[tampered.length - 1] ^= 0xff;
    expect(() => verifyCrx3Buffer(tampered)).toThrow(/signature/i);
  });

  it('enforces [hidden] { display: none !important } in popup.css and welcome.css (no blank amber banner)', () => {
    const root = path.resolve(import.meta.dirname, '..');
    const popupCss = fs.readFileSync(path.join(root, 'src/popup/popup.css'), 'utf8');
    const welcomeCss = fs.readFileSync(path.join(root, 'src/welcome/welcome.css'), 'utf8');
    expect(popupCss).toMatch(/\[hidden\]\s*\{\s*display:\s*none\s*!important;\s*\}/);
    expect(welcomeCss).toMatch(/\[hidden\]\s*\{\s*display:\s*none\s*!important;\s*\}/);
  });
});
