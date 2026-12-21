import type { EntryCategory } from './soul';

export interface DiaryEntry {
  id: string;
  title: string;
  created_at: string | null;
  updated_at: string;
  revision: number;
  source_soul_id: string | null;
  imported_at: string | null;
}

export interface DiaryDetail extends DiaryEntry {
  content: string;
  total_chars: number;
  offset: number;
  next_offset: number | null;
}

export interface DiaryPage {
  items: (DiaryEntry & { excerpt?: string })[];
  page: number;
  page_size: number;
  total: number;
  has_more: boolean;
  skipped_count?: number;
}

export interface DiaryMigrationPreview {
  snapshot: string;
  entries: {
    id: string;
    title: string;
    category: EntryCategory;
    enabled: boolean;
    char_count: number;
    recommended: boolean;
    eligible: boolean;
    impact: string;
  }[];
}

export interface DiaryMigrationResult {
  backup_id: string;
  migrated: { source_soul_id: string; diary_id: string }[];
}

export interface DiaryMigrationBackup {
  backup_id: string;
  created_at: string;
  status: 'pending' | 'completed' | 'restoring' | 'restored';
  entries: { source_soul_id: string; diary_id: string; title: string }[];
}
