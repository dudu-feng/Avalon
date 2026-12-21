import { beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import {
  copyDiaryToSoul, executeDiaryMigration, getDiaryEntry, getFullDiaryEntry,
  listDiaryPage, recoverDiaryMigration, restoreDiaryMigration, updateDiaryEntry,
} from './diaryApi';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
const ipc = vi.mocked(invoke);

beforeEach(() => ipc.mockClear());

describe('日记桌面 IPC', () => {
  it('无关键词用列表，有关键词才检索正文，并传当前页和时间范围', async () => {
    await listDiaryPage('', 2, '2026-12-01T00:00:00Z');
    await listDiaryPage('工作流', 1, undefined, '2026-12-02T00:00:00Z');
    expect(ipc.mock.calls).toEqual([
      ['list_diary_entries', { page: 2, from: '2026-12-01T00:00:00Z', to: undefined }],
      ['search_diary_entries', { page: 1, query: '工作流', from: undefined, to: '2026-12-02T00:00:00Z' }],
    ]);
  });

  it('续读、完整编辑、保存和复制均传预览版本', async () => {
    await getDiaryEntry('diary-1', 2_000, 3);
    await getFullDiaryEntry('diary-1', 3);
    await updateDiaryEntry('diary-1', 3, '标题', '原文\n');
    await copyDiaryToSoul('diary-1', 3, 'profile');
    expect(ipc.mock.calls).toEqual([
      ['get_diary_entry', { id: 'diary-1', offset: 2_000, revision: 3 }],
      ['get_diary_entry_for_edit', { id: 'diary-1', revision: 3 }],
      ['update_diary_entry', { id: 'diary-1', revision: 3, title: '标题', content: '原文\n' }],
      ['copy_diary_entry_to_soul', { id: 'diary-1', revision: 3, category: 'profile' }],
    ]);
  });

  it('显式区分继续与撤回迁移，保留快照和启用确认', async () => {
    await executeDiaryMigration('snapshot', ['soul-a'], true);
    await recoverDiaryMigration('backup');
    await restoreDiaryMigration('backup');
    expect(ipc.mock.calls).toEqual([
      ['execute_soul_diary_migration', { snapshot: 'snapshot', selectedIds: ['soul-a'], confirmEnabled: true }],
      ['recover_soul_diary_migration', { backupId: 'backup' }],
      ['restore_soul_diary_migration', { backupId: 'backup' }],
    ]);
  });
});
