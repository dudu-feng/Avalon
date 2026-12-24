import type { ImageRecipient, VisionStatus } from '../../../types/file';

export type ImageSendPlan = Pick<VisionStatus, 'recipients' | 'confirm_before_send'>;
const ACK_KEY = 'avalon.vision.acknowledged_recipients.v1';

// 浏览器存储不可用时仍允许本次明确确认，下次重新询问。
export function readImageAcknowledgements(storage?: Storage): string[] {
  try {
    const parsed: unknown = JSON.parse((storage ?? localStorage).getItem(ACK_KEY) ?? '[]');
    return Array.isArray(parsed) ? parsed.filter((item): item is string => typeof item === 'string') : [];
  } catch { return []; }
}
export function missingImageRecipients(plan: ImageSendPlan, storage?: Storage): ImageRecipient[] {
  const known = readImageAcknowledgements(storage);
  return plan.confirm_before_send ? plan.recipients.filter((recipient) => !known.includes(recipient.id)) : [];
}
export function confirmImagePlan(shown: ImageSendPlan, current: ImageSendPlan, storage?: Storage): { ready: boolean; acknowledgements: string[] } {
  if (!current.confirm_before_send) return { ready: true, acknowledgements: [] };
  const ids = (plan: ImageSendPlan) => plan.recipients.map((recipient) => recipient.id).sort();
  if (JSON.stringify(ids(shown)) !== JSON.stringify(ids(current))) return { ready: false, acknowledgements: [] };
  const acknowledgements = ids(shown);
  try {
    (storage ?? localStorage).setItem(ACK_KEY, JSON.stringify([...new Set([...readImageAcknowledgements(storage), ...acknowledgements])]));
  } catch { /* 本次明确确认仍有效。 */ }
  return { ready: true, acknowledgements };
}
