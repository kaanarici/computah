import { createHash, randomBytes } from 'node:crypto';

export const newId = (prefix: 'C' | 'CAP' | 'R' | 'K' | 'T' | 'ENV'): string =>
  `${prefix}-${randomBytes(6).toString('hex')}`;

export const sha256 = (text: string): string => createHash('sha256').update(text).digest('hex');
