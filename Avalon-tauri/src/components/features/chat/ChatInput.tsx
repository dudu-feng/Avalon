import { memo, useEffect, useRef, useState } from 'react';
import type { ChangeEvent, ClipboardEvent, DragEvent, KeyboardEvent } from 'react';
import { Button, CircleProgress, ConfirmDialog, Dropdown, Tooltip } from '../../ui';
import { saveAttachment, visionStatus } from '../../../lib/fileApi';
import { confirmImagePlan, missingImageRecipients } from './visionConfirmation';
import type { ImageSendPlan } from './visionConfirmation';
import type { ContextUsage, DeliveryFileSelection, MessageAttachment } from '../../../types/chat';
import { attachmentInputError, canDeliverAttachment, DELIVERY_EXTENSIONS } from './attachmentInput';
import styles from './ChatInput.module.css';

export interface ModelOption {
  name: string;
  modelname: string;
}

export interface ChatInputProps {
  onSubmit: (text: string, attachments: MessageAttachment[], deliveryFiles: DeliveryFileSelection[], imageAcknowledgements: string[]) => Promise<boolean | void> | boolean | void;
  onStop: () => void;
  isBusy?: boolean;
  /** 外部状态不允许发送（如后台渠道仍在流式输出），输入框保持可编辑 */
  sendDisabled?: boolean;
  models?: ModelOption[];
  activeModel?: string;
  onModelChange?: (name: string) => void;
  contextUsage?: ContextUsage | null;
  /** 主动压缩当前上下文（进度圈点击确认后触发） */
  onCompress?: () => Promise<void> | void;
  /** 是否正在主动压缩（进度圈禁用 + 防止重复触发） */
  compressing?: boolean;
  /** 视觉能力可用时允许附件参与图片理解 */
  visionEnabled?: boolean;
  /** 当前模型支持图片，但视觉总开关没开（提示去设置页启用） */
  visionCapableButDisabled?: boolean;
}

/** textarea 自动增长的封顶高度（与 CSS 的 max-height 一致） */
const MAX_HEIGHT = 160;

/** 单条消息最多携带的附件数，与后端 MAX_ATTACHMENTS_PER_MESSAGE 一致 */
const MAX_ATTACHMENTS = 4;

interface PendingAttachment extends DeliveryFileSelection {
  interpretImage: boolean;
  deliverable: boolean;
  mime: string;
  size: number;
  sha256: string;
  /** 本地预览 URL（object URL），发送或移除时释放 */
  previewUrl?: string;
}

function revokePreview(attachment: PendingAttachment) {
  if (attachment.previewUrl) URL.revokeObjectURL(attachment.previewUrl);
}

function ChatInputImpl({
  onSubmit,
  onStop,
  isBusy = false,
  sendDisabled = false,
  models = [],
  activeModel = '',
  onModelChange = () => {},
  contextUsage,
  onCompress,
  compressing = false,
  visionEnabled = false,
  visionCapableButDisabled = false,
}: ChatInputProps) {
  const [value, setValue] = useState('');
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [stopConfirmOpen, setStopConfirmOpen] = useState(false);
  const [visionConfirmOpen, setVisionConfirmOpen] = useState(false);
  const [visionPlan, setVisionPlan] = useState<ImageSendPlan | null>(null);
  const preparingRef = useRef(false);
  const valueRef = useRef('');
  const [attachments, setAttachments] = useState<PendingAttachment[]>([]);
  const [uploading, setUploading] = useState(false);
  const [attachmentError, setAttachmentError] = useState('');
  const [dragging, setDragging] = useState(false);
  const fieldRef = useRef<HTMLTextAreaElement>(null);
  const fileRef = useRef<HTMLInputElement>(null);
  const attachmentsRef = useRef<PendingAttachment[]>([]);
  /** 等待外发确认期间的发送内容；取消时保留输入框与附件 */
  const pendingSendRef = useRef<{
    text: string;
    attachments: MessageAttachment[];
    deliveryFiles: DeliveryFileSelection[];
    plan: ImageSendPlan;
  } | null>(null);
  /** 上传互斥：拖拽与选择器可能并发触发，不串行会突破 MAX_ATTACHMENTS 上限 */
  const uploadingRef = useRef(false);
  /** 落盘期间页面可能已卸载，返回后先检查再更新状态或创建预览 URL。 */
  const mountedRef = useRef(true);

  // 预览 URL 与组件生命周期绑定：移除/发送时主动释放，卸载时兜底
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      attachmentsRef.current.forEach(revokePreview);
    };
  }, []);

  const updateAttachments = (items: PendingAttachment[]) => {
    attachmentsRef.current = items;
    setAttachments(items);
  };

  const addFiles = async (list: FileList) => {
    if (uploadingRef.current || visionConfirmOpen) return;
    uploadingRef.current = true;
    setUploading(true);
    const errors: string[] = [];
    try {
      for (const file of Array.from(list)) {
        if (attachmentsRef.current.length >= MAX_ATTACHMENTS) {
          errors.push(`每条消息最多添加 ${MAX_ATTACHMENTS} 份附件`);
          break;
        }
        const error = attachmentInputError(file, visionEnabled);
        if (error) {
          errors.push(`「${file.name}」${error}`);
          continue;
        }
        try {
          const stored = await saveAttachment(file, { source: 'upload' });
          if (!mountedRef.current) return;
          const isImage = stored.mime.startsWith('image/');
          const deliverable = canDeliverAttachment(file.name, stored.mime, stored.size);
          if (!deliverable && !(visionEnabled && isImage)) {
            errors.push(`「${file.name}」的内容与附件格式不匹配`);
            continue;
          }
          const pending: PendingAttachment = {
            interpretImage: visionEnabled && isImage,
            deliverable,
            path: stored.path,
            name: stored.original_name || file.name || '附件',
            mime: stored.mime,
            size: stored.size,
            sha256: stored.sha256,
            previewUrl: isImage ? URL.createObjectURL(file) : undefined,
          };
          updateAttachments([...attachmentsRef.current, pending]);
        } catch (e) {
          errors.push(`无法添加「${file.name}」：${String(e)}`);
        }
      }
    } finally {
      uploadingRef.current = false;
      if (mountedRef.current) {
        setUploading(false);
        setAttachmentError(errors.join('；'));
      }
    }
  };

  const removeAttachment = (target: PendingAttachment) => {
    revokePreview(target);
    updateAttachments(attachmentsRef.current.filter((a) => a !== target));
  };

  // 自动增长：先复位再按内容撑高，封顶后内部滚动
  const adjustHeight = () => {
    const field = fieldRef.current;
    if (!field) return;
    field.style.height = 'auto';
    field.style.height = `${Math.min(field.scrollHeight, MAX_HEIGHT)}px`;
  };

  const sendNow = async (text: string, payload: MessageAttachment[], deliveryFiles: DeliveryFileSelection[], acknowledgements: string[]) => {
    const submittedValue = text;
    const submittedAttachments = attachmentsRef.current.filter((item) => payload.some((image) => image.path === item.path) || deliveryFiles.some((file) => file.path === item.path));
    const accepted = await onSubmit(text, payload, deliveryFiles, acknowledgements);
    if (accepted === false || !mountedRef.current) return;
    // 请求期间新输入的草稿和新加的附件仍保留。
    if (valueRef.current.trim() === submittedValue) {
      valueRef.current = '';
      setValue('');
      if (fieldRef.current) fieldRef.current.style.height = 'auto';
    }
    setAttachmentError('');
    submittedAttachments.forEach(revokePreview);
    updateAttachments(attachmentsRef.current.filter((item) => !submittedAttachments.includes(item)));
  };

  const submit = async () => {
    if (pendingSendRef.current || preparingRef.current) return;
    const trimmed = value.trim();
    const selected = attachmentsRef.current;
    if ((!trimmed && selected.length === 0) || isBusy || sendDisabled || uploadingRef.current) return;

    if (selected.some((a) => !a.deliverable && (!visionEnabled || !a.interpretImage))) {
      setAttachmentError('有图片需要启用视觉模型才能发送，请启用视觉或移除该图片。');
      return;
    }

    const payload: MessageAttachment[] = selected.filter((a) => visionEnabled && a.interpretImage).map((a) => ({
      path: a.path,
      mime: a.mime,
      size: a.size,
      sha256: a.sha256,
      original_name: a.name,
    }));
    const deliveryFiles = selected.filter((a) => a.deliverable).map(({ path, name }) => ({ path, name }));

    preparingRef.current = true;
    try {
      if (payload.length > 0) {
        const plan = await visionStatus();
        if (!mountedRef.current) return;
        if (missingImageRecipients(plan).length > 0) {
          pendingSendRef.current = { text: trimmed, attachments: payload, deliveryFiles, plan };
          setVisionPlan(plan);
          setVisionConfirmOpen(true);
          return;
        }
        await sendNow(trimmed, payload, deliveryFiles, plan.recipients.map((recipient) => recipient.id));
      } else {
        await sendNow(trimmed, payload, deliveryFiles, []);
      }
    } catch (error) {
      if (mountedRef.current) setAttachmentError(String(error));
    } finally { preparingRef.current = false; }
  };

  const confirmVisionSend = async () => {
    const pending = pendingSendRef.current;
    if (!pending || preparingRef.current || isBusy || sendDisabled) return;
    preparingRef.current = true;
    try {
      const current = await visionStatus();
      if (!mountedRef.current || pendingSendRef.current !== pending) return;
      const confirmed = confirmImagePlan(pending.plan, current);
      if (!confirmed.ready) {
        pendingSendRef.current = { ...pending, plan: current };
        setVisionPlan(current);
        setAttachmentError('图片接收方已变化，请核对新的接收方后确认。');
        return;
      }
      pendingSendRef.current = null;
      setVisionConfirmOpen(false);
      await sendNow(pending.text, pending.attachments, pending.deliveryFiles, confirmed.acknowledgements);
    } catch (error) {
      if (mountedRef.current) setAttachmentError(String(error));
    } finally { preparingRef.current = false; }
  };

  const cancelVisionSend = () => {
    setVisionConfirmOpen(false);
    pendingSendRef.current = null;
  };

  // 停止前说明本轮记录如何保留。
  const handleStop = () => {
    setStopConfirmOpen(false);
    onStop();
  };

  // 确认框确认：关弹窗后触发主动压缩（错误仅记日志，不打断输入流程）
  const handleCompress = async () => {
    setConfirmOpen(false);
    if (!onCompress || compressing) return;
    try {
      await onCompress();
    } catch (e) {
      console.error('压缩上下文失败:', e);
    }
  };

  const onChange = (e: ChangeEvent<HTMLTextAreaElement>) => {
    valueRef.current = e.currentTarget.value;
    setValue(e.currentTarget.value);
    adjustHeight();
  };

  const onKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    // Enter 发送（Shift+Enter 换行）；IME 组合态中的 Enter 不触发
    if (e.key === 'Enter' && !e.shiftKey && !e.nativeEvent.isComposing) {
      e.preventDefault();
      submit();
    }
  };

  // 粘贴截图：剪贴板里的图片没有本地路径，直接交给 saveAttachment 落盘
  const onPaste = (e: ClipboardEvent<HTMLTextAreaElement>) => {
    const files = e.clipboardData.files;
    if (files.length > 0) {
      e.preventDefault();
      void addFiles(files);
    }
  };

  const onDragOver = (e: DragEvent<HTMLDivElement>) => {
    if (e.dataTransfer.types.includes('Files')) {
      e.preventDefault();
      setDragging(true);
    }
  };

  const onDrop = (e: DragEvent<HTMLDivElement>) => {
    e.preventDefault();
    setDragging(false);
    void addFiles(e.dataTransfer.files);
  };

  return (
    <>
      <div
        className={`${styles.card} ${dragging ? styles.dragging : ''}`}
        onDragOver={onDragOver}
        onDragLeave={() => setDragging(false)}
        onDrop={onDrop}
      >
        {attachments.length > 0 && (
          <div className={styles.attachments}>
            {attachments.map((a) => (
              <div key={a.path} className={styles.attachment}>
                {a.previewUrl ? (
                  <img className={styles.attachmentThumb} src={a.previewUrl} alt={a.name} />
                ) : (
                  <span className={styles.attachmentLabel}>文件</span>
                )}
                <span className={styles.attachmentName} title={a.name}>
                  {a.name}
                </span>
                {a.previewUrl && !a.deliverable && <span className={styles.attachmentLabel}>仅供看图</span>}
                {visionEnabled && a.deliverable && a.previewUrl && (
                  <label className={styles.attachmentLabel}>
                    <input
                      type="checkbox"
                      checked={a.interpretImage}
                      onChange={(event) => {
                        const interpretImage = event.currentTarget.checked;
                        updateAttachments(attachmentsRef.current.map((item) =>
                          item === a ? { ...item, interpretImage } : item,
                        ));
                      }}
                    />
                    供模型看图
                  </label>
                )}
                <button
                  type="button"
                  className={styles.attachmentRemove}
                  onClick={() => removeAttachment(a)}
                  aria-label={`移除 ${a.name}`}
                  title="移除"
                >
                  ×
                </button>
              </div>
            ))}
          </div>
        )}
        {attachmentError && <p className={styles.attachmentError} role="alert">{attachmentError}</p>}
        <textarea
          ref={fieldRef}
          className={styles.field}
          value={value}
          rows={1}
          placeholder="输入消息，可拖入附件…"
          onChange={onChange}
          onKeyDown={onKeyDown}
          onPaste={onPaste}
        />
        <div className={styles.toolbar}>
          <div className={styles.left}>
            <input
              ref={fileRef}
              type="file"
              accept={[...(visionEnabled ? ['image/*'] : []), ...DELIVERY_EXTENSIONS].join(',')}
              multiple
              hidden
              onChange={(e) => {
                if (e.currentTarget.files?.length) void addFiles(e.currentTarget.files);
                e.currentTarget.value = '';
              }}
            />
            <Tooltip label={`添加图片或文件，最多 ${MAX_ATTACHMENTS} 份，交付每份最多 10 MiB${visionEnabled ? '，仅供看图最多 50 MiB' : ''}`}>
              <button
                type="button"
                className={styles.attachButton}
                onClick={() => fileRef.current?.click()}
                disabled={uploading || attachments.length >= MAX_ATTACHMENTS}
                aria-label="添加附件"
              >
                {uploading ? '上传中…' : '＋附件'}
              </button>
            </Tooltip>
            {contextUsage && (
              <Tooltip
                label={`${contextUsage.estimated ? '上下文估算' : '上下文'} ${contextUsage.used_tokens} / ${contextUsage.threshold} tokens · 点击压缩`}
              >
                <button
                  type="button"
                  className={styles.usageButton}
                  onClick={() => setConfirmOpen(true)}
                  disabled={compressing}
                  title="压缩当前上下文"
                  aria-label="压缩当前上下文"
                >
                  <CircleProgress
                    value={contextUsage.used_tokens}
                    max={contextUsage.threshold}
                    size={18}
                    strokeWidth={3}
                    label=""
                  />
                </button>
              </Tooltip>
            )}
            <span className={styles.hint}>
              {visionCapableButDisabled
                ? '看图未启用（设置 → 视觉）'
                : 'Enter 发送 · Shift+Enter 换行'}
            </span>
          </div>
          <div className={styles.right}>
            {models.length > 0 && (
              <Dropdown
                options={models.map((m) => ({ value: m.name, label: m.name }))}
                value={activeModel}
                onChange={onModelChange}
                align="end"
              />
            )}
            <Button
              size="sm"
              variant={isBusy ? 'secondary' : 'primary'}
              onClick={isBusy ? () => setStopConfirmOpen(true) : submit}
              disabled={!isBusy && (sendDisabled || uploading || (!value.trim() && attachments.length === 0))}
            >
              {isBusy ? '停止' : '发送'}
            </Button>
          </div>
        </div>
      </div>
      <ConfirmDialog
        open={confirmOpen}
        title="压缩上下文？"
        description="将当前会话的未压缩消息压缩为摘要，释放上下文空间。压缩后的原始内容仍会保留在历史记录中。"
        confirmText="压缩"
        onConfirm={handleCompress}
        onCancel={() => setConfirmOpen(false)}
      />
      <ConfirmDialog
        open={stopConfirmOpen}
        title="停止生成？"
        description="提问、已完成的工具操作和已经生成的回复会保留。正在执行的工具会完成后再停止。"
        confirmText="停止"
        danger
        onConfirm={handleStop}
        onCancel={() => setStopConfirmOpen(false)}
      />
      <ConfirmDialog
        open={visionConfirmOpen}
        title="发送图片到模型服务商？"
        description={`图片会先在本机缩放并去除 EXIF 元数据，然后可能发送给：${visionPlan?.recipients.map((recipient) => `「${recipient.name} / ${recipient.model}」 ${recipient.service}（${recipient.id.slice(0, 8)}）`).join('；') ?? ''}。请确认这些服务可信，且图片不含敏感信息。服务地址、模型或账号变化后会再次确认。`}
        confirmText="发送"
        onConfirm={confirmVisionSend}
        onCancel={cancelVisionSend}
      />
    </>
  );
}

// 流式期间 ChatPage 会随每个增量重渲染；输入框的 props 大多稳定，memo 避免
// 每次增量都重跑 Dropdown / 附件区等子树，把主线程留给正在增长的消息正文。
export const ChatInput = memo(ChatInputImpl);
