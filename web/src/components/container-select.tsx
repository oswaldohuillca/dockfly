import { useEffect, useState } from 'react';
import { i18n } from '@lingui/core';
import { msg } from '@lingui/core/macro';
import { Trans, useLingui } from '@lingui/react/macro';

import { Badge } from '@/components/ui/badge';
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '@/components/ui/select';
import { api, errorMessage } from '@/lib/api';

/** Something a proxy host or a location can point at on Dockfly's network. */
export interface DockerTarget {
  name: string;
  image: string;
  state: string;
  ports: number[];
  networks: string[];
  self: boolean;
  /** A Dockfly app: its name is a stable network alias, unlike its per-deployment container. */
  app: boolean;
}

export interface DockerTargets {
  /** False when Docker can't be reached: the name is typed by hand. */
  available: boolean;
  loaded: boolean;
  targets: DockerTarget[];
  selfNetworks: string[];
  error: string;
}

/**
 * Docker shows "sha256:…" when the image tag has moved to another version
 * (after a pull, for instance) or was deleted: we shorten it.
 */
function imageLabel(image: string) {
  if (!image.startsWith('sha256:')) return image;
  const digest = image.slice(7, 14);
  return i18n._(msg`untagged image (${digest})`);
}

/**
 * The apps (by name) and the other containers, loaded once `enabled` turns true. An app's
 * deployment containers (`dockfly-app-<name>-<deployment>`) are left out: their name changes on
 * every deploy, the app's name doesn't.
 */
export function useDockerTargets(enabled: boolean): DockerTargets {
  const [state, setState] = useState<DockerTargets>({ available: true, loaded: false, targets: [], selfNetworks: [], error: '' });
  useEffect(() => {
    if (!enabled || state.loaded) return;
    Promise.all([api.listContainers(), api.listApps().catch(() => [])])
      .then(([res, apps]) => {
        // Compose apps keep their own container names; remote ones aren't on this server.
        const local = apps.filter((a) => a.source !== 'compose' && a.server_id === null);
        const names = new Set(local.map((a) => a.name));
        const deployment = /^dockfly-app-(.+)-\d+$/;
        const containers = res.containers.filter((c) => !names.has(c.name.match(deployment)?.[1] ?? ''));
        const appTargets: DockerTarget[] = local.map((a) => ({
          name: a.name,
          image: a.image,
          state: a.state,
          ports: a.port ? [a.port] : [],
          networks: [],
          self: false,
          app: true,
        }));
        setState({
          available: res.available,
          loaded: true,
          targets: [...appTargets, ...containers.map((c) => ({ ...c, app: false }))],
          selfNetworks: res.self_networks ?? [],
          error: '',
        });
      })
      .catch((e) => setState((s) => ({ ...s, available: false, loaded: true, error: errorMessage(e) })));
  }, [enabled, state.loaded]);
  return state;
}

/** Picks an app or a container; `onChange` gets the target when it is a known one. */
export function ContainerSelect({
  value,
  onChange,
  targets,
  loaded,
}: {
  value: string;
  onChange: (name: string, target?: DockerTarget) => void;
  targets: DockerTarget[];
  loaded: boolean;
}) {
  const { t } = useLingui();
  const known = targets.some((c) => c.name === value);
  return (
    <Select value={value} onValueChange={(name) => onChange(name, targets.find((c) => c.name === name))}>
      <SelectTrigger className="w-full">
        <SelectValue placeholder={loaded ? t`Choose a container…` : t`Loading…`} />
      </SelectTrigger>
      {/* popper + max width: the dropdown stays inside the dialog. */}
      <SelectContent position="popper" className="max-w-[min(30rem,calc(100vw-2rem))]">
        {targets.map((c) => (
          <SelectItem key={`${c.app ? 'app' : 'c'}:${c.name}`} value={c.name}>
            <span className="shrink-0">{c.name}</span>
            {c.app && (
              <Badge variant="secondary" className="shrink-0">
                <Trans>app</Trans>
              </Badge>
            )}
            {c.self && (
              <Badge variant="secondary" className="shrink-0">
                <Trans>this panel</Trans>
              </Badge>
            )}
            <span className="min-w-0 truncate text-xs text-muted-foreground">
              {imageLabel(c.image)}
              {c.state && c.state !== 'running' && ` · ${c.state}`}
            </span>
          </SelectItem>
        ))}
        {value && !known && loaded && (
          <SelectItem value={value}>
            <Trans>{value} (not found)</Trans>
          </SelectItem>
        )}
      </SelectContent>
    </Select>
  );
}
