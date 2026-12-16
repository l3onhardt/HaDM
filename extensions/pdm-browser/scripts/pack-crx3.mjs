/**
 * Zero-dependency CRX3 packer & verifier (Node.js >= 20 built-in crypto + zlib only).
 * Implements Chromium CRX3 specification:
 *   - Magic: "Cr24" (4 B)
 *   - Version: 3 (u32 LE)
 *   - Header length: N (u32 LE)
 *   - CrxFileHeader protobuf (N B):
 *       field 2 (LEN): AsymmetricKeyProof { field 1: spki_der, field 2: rsa_sha256_sig }
 *       field 10000 (LEN): signed_header_data = SignedData { field 1: crx_id (16 B) }
 *   - Standard ZIP archive payload (Deflate/Store with CRC-32)
 *
 * Signature covers:
 *   "CRX3 SignedData\0" + u32_le(signed_header_data.length) + signed_header_data + zip_bytes
 */
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import zlib from 'node:zlib';

// ── Minimal Protobuf Encoder / Decoder ───────────────────────────────────────

function encodeVarint(value) {
  const bytes = [];
  let v = value >>> 0;
  while (v >= 0x80) {
    bytes.push((v & 0x7f) | 0x80);
    v >>>= 7;
  }
  bytes.push(v);
  return Buffer.from(bytes);
}

function encodeLenField(fieldNumber, data) {
  const tag = (fieldNumber << 3) | 2; // wire type 2 = length-delimited
  return Buffer.concat([encodeVarint(tag), encodeVarint(data.length), data]);
}

function decodeVarint(buf, offset) {
  let result = 0;
  let shift = 0;
  let pos = offset;
  while (pos < buf.length) {
    const b = buf[pos++];
    result |= (b & 0x7f) << shift;
    if ((b & 0x80) === 0) return { value: result >>> 0, next: pos };
    shift += 7;
  }
  throw new Error('Truncated protobuf varint');
}

function decodeLenFields(buf) {
  const fields = [];
  let pos = 0;
  while (pos < buf.length) {
    const { value: tag, next: afterTag } = decodeVarint(buf, pos);
    const fieldNumber = tag >>> 3;
    const wireType = tag & 7;
    if (wireType !== 2) {
      throw new Error(`Unexpected protobuf wire type ${wireType} on field ${fieldNumber}`);
    }
    const { value: len, next: afterLen } = decodeVarint(buf, afterTag);
    const end = afterLen + len;
    if (end > buf.length) throw new Error(`Truncated protobuf field ${fieldNumber}`);
    fields.push({ fieldNumber, data: buf.subarray(afterLen, end) });
    pos = end;
  }
  return fields;
}

// ── Minimal Deterministic ZIP Writer ─────────────────────────────────────────

const CRC_TABLE = (() => {
  const t = new Uint32Array(256);
  for (let i = 0; i < 256; i++) {
    let c = i;
    for (let k = 0; k < 8; k++) {
      c = (c & 1) ? (0xedb88320 ^ (c >>> 1)) : (c >>> 1);
    }
    t[i] = c >>> 0;
  }
  return t;
})();

function crc32(buf) {
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i++) {
    c = CRC_TABLE[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  }
  return (c ^ 0xffffffff) >>> 0;
}

function collectFiles(dir, prefix = '') {
  const entries = [];
  for (const name of fs.readdirSync(dir).sort()) {
    const full = path.join(dir, name);
    const rel = prefix ? `${prefix}/${name}` : name;
    const st = fs.statSync(full);
    if (st.isDirectory()) {
      entries.push(...collectFiles(full, rel));
    } else if (st.isFile()) {
      entries.push({ rel, data: fs.readFileSync(full) });
    }
  }
  return entries;
}

export function createZipBuffer(sourceDir) {
  const files = collectFiles(sourceDir);
  const localParts = [];
  const centralParts = [];
  let offset = 0;

  // Deterministic DOS timestamp (2026-01-01 00:00:00)
  const dosTime = 0;
  const dosDate = ((2026 - 1980) << 9) | (1 << 5) | 1;

  for (const file of files) {
    const nameBuf = Buffer.from(file.rel, 'utf8');
    const raw = file.data;
    const deflated = zlib.deflateRawSync(raw, { level: 9 });
    const useDeflate = deflated.length < raw.length;
    const method = useDeflate ? 8 : 0;
    const comp = useDeflate ? deflated : raw;
    const crc = crc32(raw);

    // Local file header (30 bytes + name)
    const lfh = Buffer.alloc(30);
    lfh.writeUInt32LE(0x04034b50, 0);
    lfh.writeUInt16LE(20, 4); // version needed
    lfh.writeUInt16LE(0x0800, 6); // UTF-8 flag
    lfh.writeUInt16LE(method, 8);
    lfh.writeUInt16LE(dosTime, 10);
    lfh.writeUInt16LE(dosDate, 12);
    lfh.writeUInt32LE(crc, 14);
    lfh.writeUInt32LE(comp.length, 18);
    lfh.writeUInt32LE(raw.length, 22);
    lfh.writeUInt16LE(nameBuf.length, 26);
    lfh.writeUInt16LE(0, 28);

    localParts.push(lfh, nameBuf, comp);

    // Central directory header (46 bytes + name)
    const cdh = Buffer.alloc(46);
    cdh.writeUInt32LE(0x02014b50, 0);
    cdh.writeUInt16LE(20, 4); // version made by
    cdh.writeUInt16LE(20, 6); // version needed
    cdh.writeUInt16LE(0x0800, 8); // UTF-8 flag
    cdh.writeUInt16LE(method, 10);
    cdh.writeUInt16LE(dosTime, 12);
    cdh.writeUInt16LE(dosDate, 14);
    cdh.writeUInt32LE(crc, 16);
    cdh.writeUInt32LE(comp.length, 20);
    cdh.writeUInt32LE(raw.length, 24);
    cdh.writeUInt16LE(nameBuf.length, 28);
    cdh.writeUInt16LE(0, 30); // extra len
    cdh.writeUInt16LE(0, 32); // comment len
    cdh.writeUInt16LE(0, 34); // disk start
    cdh.writeUInt16LE(0, 36); // internal attrs
    cdh.writeUInt32LE(0, 38); // external attrs
    cdh.writeUInt32LE(offset, 42);

    centralParts.push(cdh, nameBuf);
    offset += lfh.length + nameBuf.length + comp.length;
  }

  const centralBuf = Buffer.concat(centralParts);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(0, 4);
  eocd.writeUInt16LE(0, 6);
  eocd.writeUInt16LE(files.length, 8);
  eocd.writeUInt16LE(files.length, 10);
  eocd.writeUInt32LE(centralBuf.length, 12);
  eocd.writeUInt32LE(offset, 16);
  eocd.writeUInt16LE(0, 20);

  return Buffer.concat([...localParts, centralBuf, eocd]);
}

// ── CRX3 Signer & Verifier ───────────────────────────────────────────────────

export function computeExtensionIdFromSpki(spkiDer) {
  const hash = crypto.createHash('sha256').update(spkiDer).digest();
  let id = '';
  for (let i = 0; i < 16; i++) {
    id += String.fromCharCode(97 + ((hash[i] >> 4) & 0x0f));
    id += String.fromCharCode(97 + (hash[i] & 0x0f));
  }
  return { id, crxIdBytes: hash.subarray(0, 16) };
}

export function packCrx3Buffer(zipBytes, privateKeyPem) {
  const privateKey = crypto.createPrivateKey(privateKeyPem);
  const spkiDer = crypto.createPublicKey(privateKey).export({ type: 'spki', format: 'der' });
  const { id, crxIdBytes } = computeExtensionIdFromSpki(spkiDer);

  // SignedData { bytes crx_id = 1; }
  const signedHeaderData = encodeLenField(1, crxIdBytes);

  // CRX3 signed payload prefix: "CRX3 SignedData\0" + uint32le(len) + signedHeaderData + zipBytes
  const prefix = Buffer.from('CRX3 SignedData\0', 'ascii');
  const lenBuf = Buffer.alloc(4);
  lenBuf.writeUInt32LE(signedHeaderData.length, 0);

  const signer = crypto.createSign('RSA-SHA256');
  signer.update(prefix);
  signer.update(lenBuf);
  signer.update(signedHeaderData);
  signer.update(zipBytes);
  const signature = signer.sign(privateKey);

  // AsymmetricKeyProof { bytes public_key = 1; bytes signature = 2; }
  const proof = Buffer.concat([
    encodeLenField(1, spkiDer),
    encodeLenField(2, signature),
  ]);

  // CrxFileHeader { repeated AsymmetricKeyProof sha256_with_rsa = 2; bytes signed_header_data = 10000; }
  const header = Buffer.concat([
    encodeLenField(2, proof),
    encodeLenField(10000, signedHeaderData),
  ]);

  const preamble = Buffer.alloc(12);
  preamble.write('Cr24', 0, 4, 'ascii');
  preamble.writeUInt32LE(3, 4); // CRX version 3
  preamble.writeUInt32LE(header.length, 8);

  return {
    crx: Buffer.concat([preamble, header, zipBytes]),
    extensionId: id,
    headerLength: header.length,
    zipLength: zipBytes.length,
  };
}

export function verifyCrx3Buffer(crxBuf) {
  if (crxBuf.length < 16 || crxBuf.subarray(0, 4).toString('ascii') !== 'Cr24') {
    throw new Error('Invalid CRX3 magic');
  }
  const version = crxBuf.readUInt32LE(4);
  if (version !== 3) throw new Error(`Expected CRX version 3, got ${version}`);
  const headerLen = crxBuf.readUInt32LE(8);
  const headerEnd = 12 + headerLen;
  if (headerEnd > crxBuf.length) throw new Error('CRX3 header exceeds buffer');

  const headerBuf = crxBuf.subarray(12, headerEnd);
  const zipBytes = crxBuf.subarray(headerEnd);
  if (zipBytes.length < 4 || zipBytes.readUInt32LE(0) !== 0x04034b50) {
    throw new Error('CRX3 payload is not a valid ZIP archive');
  }

  const topFields = decodeLenFields(headerBuf);
  const proofField = topFields.find((f) => f.fieldNumber === 2);
  const signedDataField = topFields.find((f) => f.fieldNumber === 10000);
  if (!proofField || !signedDataField) {
    throw new Error('CRX3 header missing RSA proof or signed_header_data');
  }

  const proofFields = decodeLenFields(proofField.data);
  const pubKeyDer = proofFields.find((f) => f.fieldNumber === 1)?.data;
  const sig = proofFields.find((f) => f.fieldNumber === 2)?.data;
  if (!pubKeyDer || !sig) throw new Error('CRX3 proof missing public_key or signature');

  const signedFields = decodeLenFields(signedDataField.data);
  const crxId = signedFields.find((f) => f.fieldNumber === 1)?.data;
  if (!crxId || crxId.length !== 16) throw new Error('CRX3 signed_header_data missing 16-byte crx_id');

  const { id, crxIdBytes } = computeExtensionIdFromSpki(pubKeyDer);
  if (!crxId.equals(crxIdBytes)) throw new Error('CRX3 crx_id does not match public key hash');

  const prefix = Buffer.from('CRX3 SignedData\0', 'ascii');
  const lenBuf = Buffer.alloc(4);
  lenBuf.writeUInt32LE(signedDataField.data.length, 0);

  const verifier = crypto.createVerify('RSA-SHA256');
  verifier.update(prefix);
  verifier.update(lenBuf);
  verifier.update(signedDataField.data);
  verifier.update(zipBytes);

  const pubKeyObj = crypto.createPublicKey({ key: pubKeyDer, format: 'der', type: 'spki' });
  const valid = verifier.verify(pubKeyObj, sig);
  if (!valid) throw new Error('CRX3 RSA-SHA256 signature verification failed');

  return { extensionId: id, version, headerLength: headerLen, zipLength: zipBytes.length };
}

// CLI entry point
if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const root = path.resolve(import.meta.dirname, '..');
  const distDir = path.join(root, 'dist');
  const keyPath = path.join(root, 'keys/pdm-ext-dev.pem');
  const outPath = path.join(root, 'pdm-browser.crx');

  if (!fs.existsSync(path.join(distDir, 'manifest.json'))) {
    console.error('[pack-crx3] Missing dist/manifest.json — run `pnpm build` first.');
    process.exit(1);
  }
  if (!fs.existsSync(keyPath) && process.argv.includes('--if-key-present')) {
    console.log('[pack-crx3] Unpacked extension ready in dist. No signing key configured.');
    process.exit(0);
  }
  const pem = fs.readFileSync(keyPath, 'utf8');
  const zipBytes = createZipBuffer(distDir);
  const { crx, extensionId, headerLength, zipLength } = packCrx3Buffer(zipBytes, pem);
  const manifest = JSON.parse(fs.readFileSync(path.join(distDir, 'manifest.json'), 'utf8'));
  if (computeExtensionIdFromSpki(Buffer.from(manifest.key, 'base64')).id !== extensionId) {
    throw new Error('Signing key does not match manifest.key');
  }
  verifyCrx3Buffer(crx);
  fs.writeFileSync(outPath, crx);
  console.log(
    `[pack-crx3] Built & verified ${outPath} (${crx.length} bytes: header=${headerLength} B, zip=${zipLength} B, id=${extensionId})`
  );
}
