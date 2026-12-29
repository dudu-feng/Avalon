const MIB = 1024 * 1024;
const DELIVERY_LIMIT = 10 * MIB;
const VISION_LIMIT = 50 * MIB; // 与 FileStore 的 MAX_FILE_BYTES 一致
export const DELIVERY_EXTENSIONS = ['.png', '.jpg', '.jpeg', '.pdf', '.csv', '.txt', '.md'];
export const IMAGE_EXTENSION = /\.(png|jpe?g|webp|gif|bmp|tiff?)$/i;

/** 选择文件时先限制上传体积，保存后再以实际识别出的类型决定用途。 */
export function attachmentInputError(file: Pick<File, 'name' | 'type' | 'size'>, visionEnabled: boolean) {
  const name = file.name.toLowerCase();
  const image = file.type.startsWith('image/') || IMAGE_EXTENSION.test(name);
  const vision = visionEnabled && image;
  if (!vision && !DELIVERY_EXTENSIONS.some((extension) => name.endsWith(extension))) return '格式不支持';
  if (file.size === 0) return '是空文件';
  const limit = vision ? VISION_LIMIT : DELIVERY_LIMIT;
  if (file.size > limit) return `超过 ${limit / MIB} MiB`;
  return null;
}

export function canDeliverAttachment(filename: string, mime: string, size: number) {
  if (size <= 0 || size > DELIVERY_LIMIT) return false;
  const name = filename.toLowerCase();
  if (mime.startsWith('image/')) {
    return (mime === 'image/png' && name.endsWith('.png')) || (mime === 'image/jpeg' && /\.jpe?g$/.test(name));
  }
  return (name.endsWith('.pdf') && mime === 'application/pdf')
    || (/\.(csv|txt|md)$/.test(name) && mime !== 'application/pdf');
}
