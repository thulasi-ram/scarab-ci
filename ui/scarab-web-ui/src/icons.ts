// Lucide icon data (the framework-agnostic `lucide` package exports each icon as
// an IconNode — an array of [tag, attrs] primitives on a 24×24 canvas). We use
// the SAME data two ways: rendered crisp for functional UI (see components/Icon)
// and re-drawn dotted for the background doodles
// (components/Doodle) — per the doodle system in docs/DESIGN.md §5.
import {
  Bug,
  GitBranch,
  GitCommitHorizontal,
  GitPullRequest,
  Container,
  Boxes,
  Database,
  Workflow,
  Waypoints,
  Package,
  Terminal,
  KeyRound,
  ShieldCheck,
  Timer,
  Play,
  CircleDot,
  Plus,
  Search,
  ChevronRight,
  ChevronDown,
  Tag,
  Settings,
  Rocket,
  ArrowUp,
  ArrowLeft,
  RotateCw,
  RotateCcw,
  History,
  AlertTriangle,
  File,
  Folder,
  Sun,
  Moon,
  User,
  UserCheck,
  Circle,
  Pin,
  PinOff,
  Clock,
  Ban,
  Check,
  CircleX,
  CircleAlert,
  FileCode,
  Trash2,
  X,
  Copy,
  Pencil,
  Info,
  Minus,
  Pause,
  OctagonX,
  Download,
  ExternalLink,
  ListFilter,
  List,
  Maximize2,
  Plug,
  Eye,
  EyeOff,
  Upload,
  FileX,
  Users,
  Star,
} from "lucide";

// IconNode = Array<[tagName, attributes]>.
export type IconNode = ReadonlyArray<readonly [string, Record<string, string | number>]>;

const ICONS: Record<string, IconNode> = {
  bug: Bug as IconNode,
  "git-branch": GitBranch as IconNode,
  "git-commit-horizontal": GitCommitHorizontal as IconNode,
  container: Container as IconNode,
  boxes: Boxes as IconNode,
  database: Database as IconNode,
  workflow: Workflow as IconNode,
  list: List as IconNode,
  maximize: Maximize2 as IconNode,
  waypoints: Waypoints as IconNode,
  package: Package as IconNode,
  terminal: Terminal as IconNode,
  "key-round": KeyRound as IconNode,
  "shield-check": ShieldCheck as IconNode,
  timer: Timer as IconNode,
  play: Play as IconNode,
  "circle-dot": CircleDot as IconNode,
  "git-pull-request": GitPullRequest as IconNode,
  plus: Plus as IconNode,
  search: Search as IconNode,
  "chevron-right": ChevronRight as IconNode,
  "chevron-down": ChevronDown as IconNode,
  tag: Tag as IconNode,
  settings: Settings as IconNode,
  rocket: Rocket as IconNode,
  "arrow-up": ArrowUp as IconNode,
  "arrow-left": ArrowLeft as IconNode,
  "rotate-cw": RotateCw as IconNode,
  "rotate-ccw": RotateCcw as IconNode,
  history: History as IconNode,
  "alert-triangle": AlertTriangle as IconNode,
  file: File as IconNode,
  folder: Folder as IconNode,
  sun: Sun as IconNode,
  moon: Moon as IconNode,
  user: User as IconNode,
  // A step, and a gate a person releases, in a pipeline that has not run.
  circle: Circle as IconNode,
  "user-check": UserCheck as IconNode,
  // A member group among an environment's approvers.
  users: Users as IconNode,
  // The Workspace-Snapshot retention affordances: the manual pin
  // and the cold tier's time bound.
  pin: Pin as IconNode,
  "pin-off": PinOff as IconNode,
  // A repository pinned to the dashboard.
  star: Star as IconNode,
  clock: Clock as IconNode,
  // Libraries: yanks, check lists and the invoke chain.
  ban: Ban as IconNode,
  check: Check as IconNode,
  "circle-x": CircleX as IconNode,
  // A list the dashboard could not load.
  "circle-alert": CircleAlert as IconNode,
  "file-code": FileCode as IconNode,
  "trash-2": Trash2 as IconNode,
  x: X as IconNode,
  // Renaming, in a menu.
  pencil: Pencil as IconNode,
  // Duplicating an Environment.
  copy: Copy as IconNode,
  // The About page and its user-menu entry.
  info: Info as IconNode,
  // The Runs list's status marks.
  minus: Minus as IconNode,
  pause: Pause as IconNode,
  // A Run a person stopped at a gate.
  "octagon-x": OctagonX as IconNode,
  // The Run page's Manifest tab: download the file, open it on the forge.
  download: Download as IconNode,
  "external-link": ExternalLink as IconNode,
  // The Runs list's Filter button.
  filter: ListFilter as IconNode,
  // A connection's credential among the matches of a leaked-value check.
  plug: Plug as IconNode,
  // A file input in the Run dialog: who can download the file, the upload,
  // and a file that has expired.
  eye: Eye as IconNode,
  "eye-off": EyeOff as IconNode,
  upload: Upload as IconNode,
  "file-x": FileX as IconNode,
  // An exclamation mark with no outline, to sit inside a round status mark.
  exclamation: [
    ["path", { d: "M12 7v6" }],
    ["path", { d: "M12 17h.01" }],
  ],
};

export function iconNode(name: string): IconNode | undefined {
  return ICONS[name];
}
