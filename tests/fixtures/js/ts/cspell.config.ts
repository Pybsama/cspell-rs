import type { CSpellSettings } from '@cspell/cspell-types';
const base: Partial<CSpellSettings> = { version: '0.2' };
export default { ...base, words: ['wrld'], ignorePaths: ['b/**'] } satisfies CSpellSettings;
