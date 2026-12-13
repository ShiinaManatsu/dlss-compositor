import {useState} from 'react';
import {ActionButton} from '@react-spectrum/s2/ActionButton';
import {Content, InlineAlert} from '@react-spectrum/s2/InlineAlert';
import {LabeledValue} from '@react-spectrum/s2/LabeledValue';
import {Picker, PickerItem} from '@react-spectrum/s2/Picker';
import {Switch} from '@react-spectrum/s2/Switch';
import {Button} from '@react-spectrum/s2/Button';
import Refresh from '@react-spectrum/s2/icons/Refresh';
import {getAppVersion, useApp, type ColorSchemePref} from '../appState';
import {style} from '@react-spectrum/s2/style' with {type: 'macro'};

const SCHEME_OPTIONS = [
  {id: 'dark', label: '深色'},
  {id: 'light', label: '浅色'},
  {id: 'system', label: '跟随系统'}
] as const;

function formatGb(bytes: number): string {
  const gb = bytes / (1024 ** 3);
  return gb >= 100 ? `${Math.round(gb)} GB` : `${gb.toFixed(1)} GB`;
}

export function SettingsPage() {
  const app = useApp();
  const probe = app.probe;
  const winfsp = probe?.winfsp;
  const mem = probe?.memory;
  const [installMsg, setInstallMsg] = useState<string | null>(null);

  return (
    <div className={`page-settings ${style({backgroundColor: 'layer-1', borderRadius: 'xl'})}`}>
      <section className="settings-group">
        <h3 className={style({font: 'heading-sm'})}>外观</h3>
        <Picker
          label="主题"
          size="S"
          styles={style({width: 200})}
          items={SCHEME_OPTIONS}
          value={app.colorScheme}
          onChange={(key) => app.setColorScheme(String(key) as ColorSchemePref)}>
          {(item) => (
            <PickerItem key={item.id} id={item.id}>
              {item.label}
            </PickerItem>
          )}
        </Picker>
        <Button size="S" variant="secondary" styles={style({alignSelf: 'start'})} onPress={() => {
          try {
            localStorage.removeItem('dc-panel-width-export');
            localStorage.removeItem('dc-panel-width-nrtool');
          } catch { /* unavailable storage */ }
        }}>重置面板宽度</Button>
      </section>

      <section className="settings-group">
        <h3 className={style({font: 'heading-sm'})}>内存缓存</h3>
        <div className="probe-line" style={{maxWidth: 460}}>
          <LabeledValue
            label="WinFsp 驱动"
            value={winfsp?.ok ? '就绪（按需挂载，退出自动回收）' : '未安装'}
          />
          <ActionButton size="S" aria-label="刷新环境状态" onPress={() => app.refreshProbe()}>
            <Refresh />
          </ActionButton>
        </div>
        <LabeledValue
          label="系统内存"
          value={
            mem
              ? `总计 ${formatGb(mem.totalBytes)} · 可用 ${formatGb(mem.availBytes)} · 默认配额 ${mem.defaultCacheGb} GB (10%)`
              : '检测中…'
          }
        />
        {!winfsp?.ok && winfsp?.msiAvailable ? (
          <div style={{display: 'flex', alignItems: 'center', gap: 10}}>
            <Button
              size="S"
              variant="accent"
              onPress={() => {
                setInstallMsg('正在启动 WinFsp 安装向导…');
                void window.dlss.installWinfsp().then((res) => {
                  if (res.ok) {
                    setInstallMsg('安装完成后点击右侧刷新按钮');
                  } else {
                    setInstallMsg(res.error || '启动安装失败');
                  }
                });
              }}>
              安装内置 WinFsp
            </Button>
            {installMsg ? (
              <span className={style({font: 'detail-sm', color: 'neutral-subdued'})}>{installMsg}</span>
            ) : null}
          </div>
        ) : null}
        <InlineAlert variant="informative" styles={style({width: 'full'})}>
          <Content>
            导出时自动挂载纯内存缓存盘（无需管理员权限），临时 EXR 帧消费后立即释放内存；随安装包自动安装，卸载程序时同步清理。可在导出页「高级」中手动调整内存上限。
          </Content>
        </InlineAlert>
      </section>

      <section className="settings-group">
        <h3 className={style({font: 'heading-sm'})}>环境</h3>
        <LabeledValue label="Blender" value={probe?.blender.path || '未检测到'} />
        <LabeledValue label="CLI" value={probe?.cli.path || '未检测到'} />
        <Switch size="S" isSelected={app.cliLog} onChange={app.setCliLog} isDisabled={app.busy}>
          CLI 调试日志
        </Switch>
      </section>

      <section className="settings-group">
        <h3 className={style({font: 'heading-sm'})}>DLSS</h3>
        <LabeledValue label="SR / RR / FG DLL" value="310.9.16.0" />
      </section>

      <section className="settings-group">
        <h3 className={style({font: 'heading-sm'})}>关于</h3>
        <LabeledValue label="DLSS Compositor" value={`v${getAppVersion()}`} />
      </section>
    </div>
  );
}
