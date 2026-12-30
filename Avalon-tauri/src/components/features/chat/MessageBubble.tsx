import { memo, useEffect, useState } from 'react';
import { openPath } from '@tauri-apps/plugin-opener';
import type { ChatMessage, DeliveryAttachment, MessageAttachment, MessageOrigin } from '../../../types/chat';
import {
  getThumbnailDataUrl,
  openDesktopAttachment,
  channelAttachmentStatus,
  type AttachmentDeliveryStatus,
  previewDesktopAttachment,
  resolveFilePath,
  saveDesktopAttachment,
} from '../../../lib/fileApi';
import { Button } from '../../ui';
import { ThinkingBlock } from './ThinkingBlock';
import { ActionStepItem } from './ActionStepItem';
import { MarkdownContent } from './MarkdownContent';
import styles from './MessageBubble.module.css';
import { displaySender, displaySource, publicRunError } from './store/reducer';
import { IMAGE_EXTENSION } from './attachmentInput';

export interface MessageBubbleProps {
  message: ChatMessage;
}

const SOURCE_LABELS: Record<string, string> = {
  desktop: '桌面',
  feishu: '飞书',
  qq: 'QQ',
  wecom: '企业微信',
  task: '定时任务',
};

/** 历史时间串只取「月-日 时:分」，兼容 `YYYY-MM-DD HH:MM:SS` 与 RFC3339 */
function shortTime(time: string): string {
  const m = /(\d{4})-(\d{2})-(\d{2})[ T-](\d{2}):(\d{2})/.exec(time);
  return m ? `${m[2]}-${m[3]} ${m[4]}:${m[5]}` : time;
}

/** 来源 + 信任 + 时间的元信息行（桌面也显示，保持统一时间线可溯源） */
function MetaLine({ origin, time, sender }: { origin?: MessageOrigin | null; time?: string; sender?: string }) {
  const source = origin && displaySource(origin);
  const group = source === 'wecom' && origin?.chat_type === 'group';
  const label = group ? '企业微信群聊' : source ? SOURCE_LABELS[source] : '';
  const isExternal = (source === 'feishu' || source === 'qq' || source === 'wecom')
    && origin?.trust !== undefined && origin.trust !== 'owner';
  if (!label && !isExternal && !time) return null;
  return (
    <div className={styles.meta}>
      {label && (
        <span className={styles.sourceBadge} data-source={source}>
          {label}
        </span>
      )}
      {group && sender && typeof origin?.chat_id === 'string' && (
        <span className={styles.senderId} title={origin.chat_id}>群 {origin.chat_id}</span>
      )}
      {sender && <span className={styles.senderId} title={sender}>{sender}</span>}
      {isExternal && <span className={styles.externalBadge}>外部</span>}
      {time && <span className={styles.timeText}>{shortTime(time)}</span>}
    </div>
  );
}

/** 定时任务消息卡片：标题 = 任务名，正文默认折叠；模型结论作为后续 assistant 气泡展示 */
function TaskCard({ message }: { message: Extract<ChatMessage, { role: 'user' }> }) {
  const [open, setOpen] = useState(false);
  const taskName = message.origin?.task_name;
  const name = (typeof taskName === 'string' && taskName.trim()) || '定时任务';
  return (
    <div className={styles.taskCard}>
      <div className={styles.taskHead}>
        <span className={styles.taskIcon}>⏱</span>
        <span className={styles.taskTitle}>{name}</span>
        {message.time && <span className={styles.timeText}>{shortTime(message.time)}</span>}
      </div>
      <button type="button" className={styles.taskToggle} onClick={() => setOpen((v) => !v)}>
        {open ? '收起任务内容' : '展开任务内容'}
      </button>
      {open && message.content && <p className={styles.text}>{message.content}</p>}
    </div>
  );
}

/** 历史只存路径时以存储名回退；普通文件不请求缩略图，也不调用系统打开。 */
function InputAttachment({ attachment }: { attachment: MessageAttachment }) {
  const { path, mime, original_name } = attachment;
  const original = typeof original_name === 'string' && original_name.trim();
  const name = original || path.split(/[\\/]/).pop() || '附件';
  const image = typeof mime === 'string' && mime ? mime.startsWith('image/') : IMAGE_EXTENSION.test(path);
  return image
    ? <AttachmentThumb path={path} name={name} />
    : <span className={styles.selectedFile}>{name}</span>;
}

/** 单张图片附件：先取缩略图，点击用系统程序打开原图 */
function AttachmentThumb({ path, name }: { path: string; name: string }) {
  const [url, setUrl] = useState('');

  useEffect(() => {
    let alive = true;
    getThumbnailDataUrl(path)
      .then((u) => {
        if (alive) setUrl(u);
      })
      .catch((e) => console.error('加载缩略图失败:', e));
    return () => {
      alive = false;
    };
  }, [path]);

  const open = async () => {
    try {
      await openPath(await resolveFilePath(path));
    } catch (e) {
      console.error('打开图片失败:', e);
    }
  };

  return (
    <button type="button" className={styles.attachmentItem} onClick={open} title={`打开 ${name}`}>
      {url ? (
        <img className={styles.attachmentImage} src={url} alt={name} loading="lazy" />
      ) : (
        <span className={styles.attachmentFallback}>{name}</span>
      )}
    </button>
  );
}

const DELIVERY_STATUS: Record<AttachmentDeliveryStatus, string> = {
  pending: '等待渠道发送',
  sent: '渠道已接收',
  failed: '发送失败 · 本地副本仍可另存',
  unknown: '送达待确认 · 请先查看渠道',
};

function DeliveryImage({ attachment }: { attachment: DeliveryAttachment }) {
  const { id, name } = attachment;
  const [preview, setPreview] = useState('');
  const [opening, setOpening] = useState(false);
  const [error, setError] = useState('');

  useEffect(() => {
    let active = true;
    previewDesktopAttachment(id).then((url) => {
      if (active) setPreview(url);
    }).catch(() => {
      if (active) setPreview('');
    });
    return () => { active = false; };
  }, [id]);

  const open = async () => {
    setOpening(true);
    setError('');
    try {
      await openDesktopAttachment(id);
    } catch {
      setError('无法打开原图');
    } finally {
      setOpening(false);
    }
  };

  return (
    <button
      type="button"
      className={styles.deliveryPreview}
      disabled={opening}
      onClick={() => void open()}
      aria-label={`查看原图 ${name}`}
      title={error || '查看原图'}
    >
      {preview ? (
        <img src={preview} alt={name} loading="lazy" onError={() => setPreview('')} />
      ) : '查看原图'}
      {error && <span className={styles.imageOpenError} role="alert">{error}</span>}
    </button>
  );
}

function DeliveryStatus({ id }: { id: string }) {
  const [status, setStatus] = useState<AttachmentDeliveryStatus>();
  useEffect(() => {
    let active = true;
    let attempts = 0;
    let timer: number | undefined;
    const refresh = async () => {
      try {
        const current = await channelAttachmentStatus(id);
        if (!active) return;
        setStatus(current);
        if (current === 'sent' || current === 'failed') return;
      } catch {
        if (!active) return;
        setStatus('unknown');
      }
      if (++attempts < 36) timer = window.setTimeout(() => void refresh(), attempts < 6 ? 2_000 : 10_000);
    };
    void refresh();
    return () => { active = false; window.clearTimeout(timer); };
  }, [id]);

  return <span className={styles.deliveryDetail}>{status ? DELIVERY_STATUS[status] : '正在查询投递状态'}</span>;
}

function DeliveryAttachmentCard({ attachment, external }: {
  attachment: DeliveryAttachment;
  external: boolean;
}) {
  const { id, name, caption, size } = attachment;
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');

  const save = async () => {
    setSaving(true);
    setError('');
    try {
      await saveDesktopAttachment(id);
    } catch {
      setError('另存失败');
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className={styles.deliveryCard}>
      <div className={styles.deliveryInfo}>
        <span className={styles.deliveryName}>{name}</span>
        <span className={styles.deliveryDetail}>{size.toLocaleString()} B</span>
        {caption && <span className={styles.deliveryDetail}>{caption}</span>}
        {external && <DeliveryStatus id={id} />}
        <Button
          size="sm"
          variant="secondary"
          disabled={saving}
          onClick={() => void save()}
          aria-label={`另存 ${name}`}
        >
          {saving ? '另存中…' : '另存…'}
        </Button>
        {error && <span className={styles.deliveryError} role="alert">{error}</span>}
      </div>
    </div>
  );
}

function MessageBubbleImpl({ message }: MessageBubbleProps) {
  // tool 消息：独立折叠卡片（左对齐，不套气泡外壳，参数/结果自包含）
  if (message.role === 'tool') {
    return (
      <div className={`${styles.row} ${styles.assistant}`}>
        <MetaLine origin={message.origin} time={message.time} />
        <div className={styles.tool}>
          <ActionStepItem tool={message.tool} />
        </div>
      </div>
    );
  }

  // compress 消息：压缩上下文的过程提示条（居中，不套气泡外壳，不入历史）
  if (message.role === 'compress') {
    const label =
      message.status === 'running'
        ? '正在压缩上下文…'
        : message.status === 'done'
          ? '上下文已压缩'
          : `压缩上下文失败${message.error ? `：${message.error}` : ''}`;
    return (
      <div className={styles.compressRow}>
        {message.status === 'running' ? (
          <span className={styles.compressSpinner} />
        ) : (
          <span className={styles.compressIcon}>{message.status === 'done' ? '✓' : '✗'}</span>
        )}
        <span className={styles.compressLabel} data-status={message.status}>
          {label}
        </span>
      </div>
    );
  }

  const isUser = message.role === 'user';
  const isError = message.status === 'error';
  const isStreaming = message.status === 'streaming';
  const source = message.origin?.source;
  const external = source === 'feishu' || source === 'qq' || source === 'wecom';

  const rowClass = [styles.row, isUser ? styles.user : styles.assistant, isError && styles.error]
    .filter(Boolean)
    .join(' ');

  if (isUser) {
    // 定时任务不用普通用户气泡：以任务卡片呈现，避免把任务名当成用户发言
    if (displaySource(message.origin) === 'task') {
      return (
        <div className={`${styles.row} ${styles.assistant}`}>
          <TaskCard message={message} />
        </div>
      );
    }
    const imageNames = message.attachments?.map((image) => image.original_name) ?? [];
    const otherFileNames = message.deliveryFileNames?.filter((name) => {
      const index = imageNames.indexOf(name);
      if (index < 0) return true;
      imageNames.splice(index, 1);
      return false;
    });
    return (
      <div className={rowClass}>
        <MetaLine origin={message.origin} time={message.time} sender={displaySender(message.origin)} />
        <div className={styles.bubble}>
          {message.attachments && message.attachments.length > 0 && (
            <div className={styles.attachmentGrid}>
              {message.attachments.map((a, index) => (
                <InputAttachment key={`${a.path}-${index}`} attachment={a} />
              ))}
            </div>
          )}
          {!!otherFileNames?.length && (
            <ul className={styles.selectedFiles} aria-label="本轮附件">
              {otherFileNames.map((name, index) => (
                <li key={index} className={styles.selectedFile}>{name}</li>
              ))}
            </ul>
          )}
          {message.content && <p className={styles.text}>{message.content}</p>}
        </div>
      </div>
    );
  }

  return (
    <div className={rowClass}>
      <MetaLine origin={message.origin} time={message.time} />
      <div className={styles.bubble}>
        {isStreaming && !message.thought && !message.content && (
          <span className={styles.timeText} role="status">正在等待模型响应…</span>
        )}
        {message.thought && <ThinkingBlock thought={message.thought} />}
        {message.content && (
          <MarkdownContent streaming={isStreaming}>{message.content}</MarkdownContent>
        )}
        {isError && <p className={styles.text}>{publicRunError(message.error)}</p>}
        {!!message.deliveryAttachments?.length && (
          <div className={styles.attachmentGrid}>
            {message.deliveryAttachments.map((attachment) => attachment.kind === 'image' ? (
              <div key={attachment.id} className={styles.deliveryInfo}>
                <DeliveryImage attachment={attachment} />
                {external && <DeliveryStatus id={attachment.id} />}
              </div>
            ) : (
              <DeliveryAttachmentCard key={attachment.id} attachment={attachment} external={external} />
            ))}
          </div>
        )}
        {message.status === 'stopped' && <p className={styles.timeText}>已停止</p>}
      </div>
    </div>
  );
}

// 历史消息对象在流式过程中保持引用不变，memo 让它们完全跳过重渲染；
// 只有正在增长的流式气泡需要重新执行 Markdown 解析。
export const MessageBubble = memo(MessageBubbleImpl);
