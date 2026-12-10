/** The only variables a child the service starts for agent or person code inherits: no keys, tokens or service paths. */
const ALLOWED = [
  'PATH',
  'HOME',
  'USER',
  'LOGNAME',
  'SHELL',
  'LANG',
  'TERM',
  'TMPDIR',
  'TZ',
  'PYTHONIOENCODING',
  'LC_ALL',
  'LC_COLLATE',
  'LC_CTYPE',
  'LC_MESSAGES',
  'LC_MONETARY',
  'LC_NUMERIC',
  'LC_TIME',
  'LC_ADDRESS',
  'LC_IDENTIFICATION',
  'LC_MEASUREMENT',
  'LC_NAME',
  'LC_PAPER',
  'LC_TELEPHONE',
  'MPLCONFIGDIR',
  'XDG_CACHE_HOME',
  'XDG_CONFIG_HOME',
  'XDG_DATA_HOME',
  'SSL_CERT_FILE',
  'SSL_CERT_DIR',
  'REQUESTS_CA_BUNDLE',
  'CURL_CA_BUNDLE',
  'HTTP_PROXY',
  'HTTPS_PROXY',
  'NO_PROXY',
  'http_proxy',
  'https_proxy',
  'no_proxy',
];

function proxyEndpoint(value: string): string | undefined {
  if (!value.includes('@')) return value;
  const scheme = value.match(/^[a-z][a-z0-9+.-]*:\/\//i)?.[0];
  const url = URL.parse(scheme ? value : `http://${value}`);
  if (!url) return undefined;
  if (
    !value
      .slice(scheme?.length ?? 0)
      .split(/[/?#\\]/, 1)[0]
      ?.includes('@') &&
    !url.username &&
    !url.password
  )
    return value;
  url.username = '';
  url.password = '';
  return url.href.slice(scheme ? 0 : 'http://'.length).replace(/\/$/, '');
}

export function childEnv(extra?: Record<string, string>) {
  const inherited: Record<string, string> = {};
  for (const name of ALLOWED) {
    const value = process.env[name];
    if (value !== undefined) inherited[name] = value;
  }
  const env = { ...inherited, ...extra };
  for (const name of ['HTTP_PROXY', 'HTTPS_PROXY', 'http_proxy', 'https_proxy', 'ALL_PROXY', 'all_proxy']) {
    if (env[name] === undefined) continue;
    const endpoint = proxyEndpoint(env[name]);
    if (endpoint === undefined) delete env[name];
    else env[name] = endpoint;
  }
  return env;
}
