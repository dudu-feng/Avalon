import { invoke } from '@tauri-apps/api/core';
import type {
  DiaryDetail, DiaryEntry, DiaryMigrationBackup, DiaryMigrationPreview, DiaryMigrationResult, DiaryPage,
} from '../types/diary';
import type { EntryCategory, SoulEntry } from '../types/soul';

export function listDiaryPage(query: string, page: number, from?: string, to?: string) {
  const range = { page, from, to };
  return query
    ? invoke<DiaryPage>('search_diary_entries', { ...range, query })
    : invoke<DiaryPage>('list_diary_entries', range);
}

export function getDiaryEntry(id: string, offset = 0, revision?: number) {
  return invoke<DiaryDetail>('get_diary_entry', { id, offset, revision });
}

export function getFullDiaryEntry(id: string, revision: number) {
  return invoke<DiaryDetail>('get_diary_entry_for_edit', { id, revision });
}

export function createDiaryEntry(title: string, content: string) {
  return invoke<DiaryEntry>('create_diary_entry', { title, content });
}

export function updateDiaryEntry(id: string, revision: number, title: string, content: string) {
  return invoke<{ entry: DiaryEntry; changed: boolean }>('update_diary_entry', { id, revision, title, content });
}

export function deleteDiaryEntry(id: string, revision: number) {
  return invoke<DiaryEntry>('delete_diary_entry', { id, revision });
}

export function copyDiaryToSoul(id: string, revision: number, category: EntryCategory) {
  return invoke<SoulEntry>('copy_diary_entry_to_soul', { id, revision, category });
}

export function previewDiaryMigration() {
  return invoke<DiaryMigrationPreview>('preview_soul_diary_migration');
}

export function executeDiaryMigration(snapshot: string, selectedIds: string[], confirmEnabled: boolean) {
  return invoke<DiaryMigrationResult>('execute_soul_diary_migration', { snapshot, selectedIds, confirmEnabled });
}

export function listDiaryMigrationBackups() {
  return invoke<DiaryMigrationBackup[]>('list_soul_diary_migration_backups');
}

export function recoverDiaryMigration(backupId: string) {
  return invoke<DiaryMigrationResult>('recover_soul_diary_migration', { backupId });
}

export function restoreDiaryMigration(backupId: string) {
  return invoke<DiaryMigrationResult>('restore_soul_diary_migration', { backupId });
}
