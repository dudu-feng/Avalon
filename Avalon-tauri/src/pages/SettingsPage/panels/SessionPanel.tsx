// 会话标签页：压缩、预算与检索参数。

import { Card, Dropdown, Input } from '../../../components/ui';
import type { AppConfig, SearchMode, ToolContextMode } from '../../../types/config';
import { SEARCH_MODES } from '../constants';
import { onNumber } from '../helpers';
import type { UpdateConfig } from '../types';
import styles from '../SettingsPage.module.css';

interface Props {
  config: AppConfig;
  update: UpdateConfig;
}

export function SessionPanel({ config, update }: Props) {
  return (
    
    <Card eyebrow="会话记忆" title="压缩与检索" description="上下文预算、自动压缩、渐进式总结与检索模式。">
      <div className={styles.grid}>
        <Input
          label="旧版绝对阈值 compress_threshold"
          type="number"
          step="1"
          value={config.session_memory.compress_threshold}
          onChange={onNumber((n) =>
            update('session_memory', { ...config.session_memory, compress_threshold: n }),
          )}
        />
        <Input
          label="上下文窗口 context_window"
          type="number"
          step="1"
          value={config.session_memory.context_window}
          onChange={onNumber((n) =>
            update('session_memory', { ...config.session_memory, context_window: n }),
          )}
        />
        <Input
          label="输出预留 max_output_tokens"
          type="number"
          step="1"
          value={config.session_memory.max_output_tokens}
          onChange={onNumber((n) =>
            update('session_memory', { ...config.session_memory, max_output_tokens: n }),
          )}
        />
        <Input
          label="安全余量 safety_margin_ratio"
          type="number"
          step="0.01"
          value={config.session_memory.safety_margin_ratio}
          onChange={onNumber((n) =>
            update('session_memory', { ...config.session_memory, safety_margin_ratio: n }),
          )}
        />
        <Input
          label="压缩触发比例 compress_trigger_ratio"
          type="number"
          step="0.01"
          value={config.session_memory.compress_trigger_ratio}
          onChange={onNumber((n) =>
            update('session_memory', { ...config.session_memory, compress_trigger_ratio: n }),
          )}
        />
        <Input
          label="记忆预算比例 memory_budget_ratio"
          type="number"
          step="0.01"
          value={config.session_memory.memory_budget_ratio}
          onChange={onNumber((n) =>
            update('session_memory', { ...config.session_memory, memory_budget_ratio: n }),
          )}
        />
        <Input
          label="工具结果落盘阈值 artifact_threshold_bytes"
          type="number"
          step="1"
          value={config.session_memory.artifact_threshold_bytes}
          onChange={onNumber((n) =>
            update('session_memory', { ...config.session_memory, artifact_threshold_bytes: n }),
          )}
        />
        <Input
          label="最大块数 max_chunks"
          type="number"
          step="1"
          value={config.session_memory.max_chunks}
          onChange={onNumber((n) =>
            update('session_memory', { ...config.session_memory, max_chunks: n }),
          )}
        />
        <Input
          label="上下文块数 context_chunks"
          type="number"
          step="1"
          value={config.session_memory.context_chunks}
          onChange={onNumber((n) =>
            update('session_memory', { ...config.session_memory, context_chunks: n }),
          )}
        />
        <Input
          label="保留最近轮数 preserve_recent_rounds"
          type="number"
          step="1"
          value={config.session_memory.preserve_recent_rounds}
          onChange={onNumber((n) =>
            update('session_memory', { ...config.session_memory, preserve_recent_rounds: n }),
          )}
        />
        <Dropdown
          label="工具上下文模式"
          options={[
            { value: 'observe', label: '仅统计（不精简消息）' },
            { value: 'off', label: '关闭' },
            { value: 'auto', label: '自动精简' },
          ]}
          value={config.session_memory.tool_context_mode}
          onChange={(v) =>
            update('session_memory', {
              ...config.session_memory,
              tool_context_mode: v as ToolContextMode,
            })
          }
        />
        <Dropdown
          label="检索模式 search_mode"
          options={SEARCH_MODES}
          value={config.session_memory.search_mode}
          onChange={(v) =>
            update('session_memory', { ...config.session_memory, search_mode: v as SearchMode })
          }
        />
      </div>
    </Card>
  );
}
