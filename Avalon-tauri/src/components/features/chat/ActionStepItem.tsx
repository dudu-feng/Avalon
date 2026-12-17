import { useRef, useState } from 'react';
import { readToolResultPage } from '../../../lib/chatApi';
import type { ToolCallRecord } from '../../../types/chat';
import styles from './ActionStepItem.module.css';

export interface ActionStepItemProps {
  tool: ToolCallRecord;
}

function formatArgs(args: unknown): string {
  if (typeof args === 'string') return args;
  if (args === undefined || args === null) return '';
  return JSON.stringify(args);
}

const STATUS_LABELS: Record<ToolCallRecord['status'], string> = {
  running: '执行中',
  success: '成功',
  failed: '失败',
  blocked: '已阻止',
  cancelled: '已取消',
  uncertain: '结果不确定',
};

function ToolResultViewer({ artifact }: { artifact: NonNullable<ToolCallRecord['artifact']> }) {
  const [result, setResult] = useState<{ content: string; nextOffset: number | null; total: number }>();
  const [loading, setLoading] = useState(false);
  const [failed, setFailed] = useState(false);
  const inFlight = useRef(false);

  async function loadPage() {
    const offset = result ? result.nextOffset : 0;
    if (inFlight.current || offset === null) return;
    inFlight.current = true;
    setLoading(true);
    setFailed(false);
    try {
      const page = await readToolResultPage(artifact.sessionId, artifact.id, offset);
      setResult({
        content: (result?.content ?? '') + page.content,
        nextOffset: page.next_offset < page.total_chars ? page.next_offset : null,
        total: page.total_chars,
      });
    } catch {
      setFailed(true);
    } finally {
      inFlight.current = false;
      setLoading(false);
    }
  }

  return (
    <div className={styles.viewer}>
      {result && (
        <pre className={styles.fullResult} tabIndex={0} role="region" aria-label="工具完整结果">
          {result.content}
        </pre>
      )}
      <div className={styles.viewerControls}>
        {(!result || result.nextOffset !== null) && (
          <button type="button" className={styles.viewerButton} onClick={loadPage} disabled={loading}>
            {loading ? '加载中…' : failed ? '重试' : result ? '加载更多' : '查看完整结果'}
          </button>
        )}
        <span role="status" className={styles.viewerStatus} title={`${artifact.bytes} 字节`}>
          {failed
            ? '无法加载工具结果，请重试。'
            : result
              ? `已加载 ${result.nextOffset ?? result.total} / ${result.total} 字符`
              : `${artifact.chars} 字符`}
        </span>
      </div>
    </div>
  );
}

/** 单个工具调用步骤卡片：默认折叠只显「状态 + 工具名」，点击展开「参数 + 结果」 */
export function ActionStepItem({ tool }: ActionStepItemProps) {
  // 执行中默认展开（便于观察进行中的调用），完成/失败后可由用户手动折叠
  const [open, setOpen] = useState(tool.status === 'running');

  const icon = tool.status === 'running' ? '⏳' : tool.status === 'success' ? '✓' : '✗';
  const argsText = tool.arguments != null ? formatArgs(tool.arguments) : '';

  return (
    <div className={styles.card}>
      <button
        type="button"
        className={styles.cardHead}
        onClick={() => setOpen((prev) => !prev)}
        aria-expanded={open}
      >
        <span
          className={styles.icon}
          data-status={tool.status}
          role="img"
          aria-label={STATUS_LABELS[tool.status]}
          title={STATUS_LABELS[tool.status]}
        >
          {icon}
        </span>
        <span className={styles.toolName}>{tool.toolName}</span>
        <span className={styles.chevron}>{open ? '▾' : '▸'}</span>
      </button>
      {open && (
        <div className={styles.cardBody}>
          {argsText && <p className={styles.args}>{argsText}</p>}
          {tool.result != null && (
            <p className={tool.status === 'success' ? styles.resultOk : styles.resultErr}>
              {tool.result}
            </p>
          )}
          {tool.artifact && (
            <ToolResultViewer
              key={JSON.stringify([tool.artifact.sessionId, tool.runId, tool.id, tool.artifact.id])}
              artifact={tool.artifact}
            />
          )}
        </div>
      )}
    </div>
  );
}
