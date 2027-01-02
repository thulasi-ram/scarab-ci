// The dark tile with an icon that marks a section of the docs, as an image.
import {
  Activity, BookOpen, Cloud, FolderGit2, GitBranch, KeyRound, Layers, Library, Play, Plug, Rocket, Scale, ShieldCheck,
  Truck, Users, Webhook, Workflow,
} from 'lucide';

const icons = {
  Activity, BookOpen, Cloud, FolderGit2, GitBranch, KeyRound, Layers, Library, Play, Plug, Rocket, Scale, ShieldCheck,
  Truck, Users, Webhook, Workflow,
};
export type IconName = keyof typeof icons;

// The tile and the three colours of DotArt.astro, as hex: this is an image.
const TILE = '#151b18';
const TONES = ['#70d0a2', '#dbbd72', '#e0956b'];

/** A data URL. `place` is the tile's place in its list, which picks the colour. */
export function iconTile(name: IconName, place: number): string {
  const shapes = icons[name]
    .map(([tag, attrs]) => `<${tag} ${Object.entries(attrs).map(([k, v]) => `${k}="${v}"`).join(' ')}/>`)
    .join('');
  const svg =
    `<svg xmlns="http://www.w3.org/2000/svg" viewBox="-8 -8 40 40"><path fill="${TILE}" d="M-8-8h40v40h-40z"/>` +
    `<g fill="none" stroke="${TONES[place % TONES.length]}" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">${shapes}</g></svg>`;
  return `data:image/svg+xml,${encodeURIComponent(svg)}`;
}
