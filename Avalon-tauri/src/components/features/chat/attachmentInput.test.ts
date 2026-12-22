import { describe, expect, it } from 'vitest';
import { attachmentInputError, canDeliverAttachment } from './attachmentInput';

const MIB = 1024 * 1024;

describe('视觉输入和附件交付的大小限制', () => {
  it.each(['webp', 'jpeg', 'png'])('大于 10 MiB 的 %s 仅在开启视觉时可供看图', (extension) => {
    const file = { name: `photo.${extension}`, type: `image/${extension}`, size: 12 * MIB };
    expect(attachmentInputError(file, true)).toBeNull();
    expect(canDeliverAttachment(file.name, file.type, file.size)).toBe(false);
    expect(attachmentInputError(file, false)).toBeTruthy();
    expect(attachmentInputError({ ...file, size: 50 * MIB }, true)).toBeNull();
    expect(attachmentInputError({ ...file, size: 50 * MIB + 1 }, true)).toContain('50 MiB');
  });

  it('交付上限包含 10 MiB，普通文件不享受视觉输入额度', () => {
    const pdf = { name: 'a.pdf', type: 'application/pdf', size: 10 * MIB + 1 };
    expect(attachmentInputError(pdf, true)).toContain('10 MiB');
    expect(canDeliverAttachment(pdf.name, pdf.type, pdf.size)).toBe(false);
    expect(canDeliverAttachment('原件.JPG', 'image/jpeg', 10 * MIB)).toBe(true);
    expect(canDeliverAttachment('原件.webp', 'image/webp', MIB)).toBe(false);
    expect(attachmentInputError({ ...pdf, size: 0 }, true)).toContain('空文件');
  });
});
