import { describe, expect, it } from 'vitest';
import {
  decodeSegmentMap,
  encodeSegmentMap,
  getBinValue,
  SEGMENT_MAP_BYTES,
  setBinValue,
} from '../src/lib/segmentMap';

describe('96-byte 128-bin Base64URL SegmentMap codec', () => {
  it('round-trips all 128 4-bit bins and 32 8-bit worker cursors losslessly', () => {
    const src = new Uint8Array(SEGMENT_MAP_BYTES);
    for (let i = 0; i < 128; i++) {
      setBinValue(src, i, i % 16);
    }
    for (let s = 0; s < 32; s++) {
      src[64 + s] = s < 8 ? s * 31 : 255;
    }

    const encoded = encodeSegmentMap(src);
    expect(encoded.length).toBe(128);
    expect(/^[A-Za-z0-9_-]{128}$/.test(encoded)).toBe(true);

    const dst = new Uint8Array(SEGMENT_MAP_BYTES);
    expect(decodeSegmentMap(encoded, dst)).toBe(true);

    for (let i = 0; i < 128; i++) {
      expect(getBinValue(dst, i)).toBe(i % 16);
    }
    for (let s = 0; s < 32; s++) {
      expect(dst[64 + s]).toBe(s < 8 ? s * 31 : 255);
    }
  });

  it('rejects malformed lengths and invalid characters', () => {
    const dst = new Uint8Array(SEGMENT_MAP_BYTES);
    expect(decodeSegmentMap('too-short', dst)).toBe(false);
    expect(decodeSegmentMap('!'.repeat(128), dst)).toBe(false);
  });
});
