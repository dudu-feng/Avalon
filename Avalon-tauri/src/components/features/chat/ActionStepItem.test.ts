import { invoke } from '@tauri-apps/api/core';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { readToolResultPage } from '../../../lib/chatApi';
import type { ToolCallRecord } from '../../../types/chat';
import { ActionStepItem } from './ActionStepItem';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

const tool: ToolCallRecord = {
  id: 'call-1',
  toolName: 'read_file',
  status: 'running',
  result: 'preview',
};

beforeEach(() => vi.resetAllMocks());

describe('tool result viewer', () => {
  it('keeps the preview visible and offers an on-demand viewer only with a reference', () => {
    const inline = renderToStaticMarkup(createElement(ActionStepItem, { tool }));
    const saved = renderToStaticMarkup(createElement(ActionStepItem, {
      tool: { ...tool, artifact: { id: 'artifact-1', sessionId: 'session-1', chars: 5000, bytes: 5100 } },
    }));

    expect(inline).toContain('preview');
    expect(inline).not.toContain('查看完整结果');
    expect(saved).toContain('preview');
    expect(saved).toContain('查看完整结果');
    expect(invoke).not.toHaveBeenCalled();
  });

  it('passes the session, artifact and character offset to Tauri', async () => {
    const page = { id: 'artifact-1', content: '你好', offset: 18, total_chars: 20, next_offset: 20 };
    vi.mocked(invoke).mockResolvedValueOnce(page);

    await expect(readToolResultPage('session-1', 'artifact-1', 18)).resolves.toEqual(page);
    expect(invoke).toHaveBeenCalledExactlyOnceWith('read_tool_result_page', {
      sessionId: 'session-1', artifactId: 'artifact-1', offset: 18,
    });
  });
});
