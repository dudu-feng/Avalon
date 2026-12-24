import { useState } from 'react';
import { Button, Card } from '../../../components/ui';
import { confirmInboundStorage, reloadConfig } from '../../../lib/settingsApi';
import type { AppConfig } from '../../../types/config';

interface Props { config: AppConfig; dirty: boolean; onReload: (config: AppConfig) => void }

export function ConfigRecoveryPanel({ config, dirty, onReload }: Props) {
  const status = config.runtime_status;
  const [roots, setRoots] = useState('');
  const [confirmed, setConfirmed] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  if (!status) return null;
  async function perform(action: () => Promise<AppConfig>) {
    setBusy(true); setError('');
    try { onReload(await action()); }
    catch (e) { setError(String(e)); }
    finally { setBusy(false); }
  }
  return (
    <>
      {status.message && (
        <Card variant="sunken" title="配置与数据位置待核对" description={status.message}>
          <p>请先保全原配置和旧目录。修复主配置后可重新读取；恢复模式中的服务需重启应用后启用。</p>
          {status.config_path && <p>主配置：{status.config_path}</p>}
          <Button disabled={busy || dirty} onClick={() => void perform(reloadConfig)}>重新读取主配置</Button>
          {dirty && <p>请先保存或处理当前草稿，避免重新读取覆盖未保存编辑。</p>}
        </Card>
      )}
      {status.environment_credentials.length > 0 && (
        <Card variant="sunken" title="凭据由环境提供">
          <p>{status.environment_credentials.join('、')} 已在运行时生效。表单展示磁盘原值，保存不会写入环境凭据；清空或修改表单只更改磁盘值，环境覆盖仍优先。</p>
        </Card>
      )}
      {status.inbound_confirmation_required && (
        <Card variant="sunken" title="确认旧版消息领取位置">
          <p>请列出曾启动旧版 Avalon 的全部工作目录，每行一个绝对路径。应用将同时核对这些目录中的领取记录。无法确认所有位置时，请保留暂停状态。</p>
          <label>旧启动目录（每行一项）<textarea rows={4} value={roots} onChange={(e) => { setRoots(e.currentTarget.value); setConfirmed(false); }} /></label>
          <label><input type="checkbox" checked={confirmed} onChange={(e) => setConfirmed(e.currentTarget.checked)} />我已保全并核对全部旧启动目录；留空表示确认没有旧记录。</label>
          <Button disabled={!confirmed || busy || dirty} onClick={() => void perform(() => confirmInboundStorage(roots.split(/\r?\n/).map((p) => p.trim()).filter(Boolean)))}>确认领取位置</Button>
        </Card>
      )}
      {error && <p role="alert">{error}</p>}
    </>
  );
}
