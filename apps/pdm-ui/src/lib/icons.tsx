// Crisp Fluent UI System Icons (Regular, 16/20px stroke/fill) + Windows 11 caption glyphs
// Zero mixed icon libraries, zero web fonts (docs/design-system.md §1.2)

import type { SVGProps } from 'react';
import type { TaskCategory, TaskKind } from '../types/ipc';

type IconProps = SVGProps<SVGSVGElement> & { size?: number };

function Svg({ size = 16, children, className, ...rest }: IconProps) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 20 20"
      fill="none"
      stroke="currentColor"
      strokeWidth={1.5}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      className={className}
      {...rest}
    >
      {children}
    </svg>
  );
}

export const PanelLeftIcon = (p: IconProps) => (
  <Svg {...p}>
    <rect x="2.75" y="3.75" width="14.5" height="12.5" rx="2.5" />
    <line x1="7.5" y1="3.75" x2="7.5" y2="16.25" />
  </Svg>
);

export const DownloadIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="M10 3.25v9.5" />
    <path d="M6.25 9.5 10 13.25l3.75-3.75" />
    <path d="M4 16.25h12" />
  </Svg>
);

export const ArrowSyncIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="M15.5 8.25A5.75 5.75 0 0 0 5.4 6.2" />
    <path d="M5 3.5v3h3" />
    <path d="M4.5 11.75A5.75 5.75 0 0 0 14.6 13.8" />
    <path d="M15 16.5v-3h-3" />
  </Svg>
);

export const CheckCircleIcon = (p: IconProps) => (
  <Svg {...p}>
    <circle cx="10" cy="10" r="7.25" />
    <path d="M6.75 10.25 9 12.5l4.25-4.75" />
  </Svg>
);

export const VideoClipIcon = (p: IconProps) => (
  <Svg {...p}>
    <rect x="2.75" y="4.25" width="14.5" height="11.5" rx="2.25" />
    <path d="M8.5 7.75 13 10l-4.5 2.25V7.75Z" fill="currentColor" stroke="none" />
  </Svg>
);

export const MagnetIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="M5.25 4v6a4.75 4.75 0 0 0 9.5 0V4" />
    <path d="M5.25 7h2.75" />
    <path d="M12 7h2.75" />
    <path d="M8 4v6a2 2 0 0 0 4 0V4" />
  </Svg>
);

export const MusicNoteIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="M8.5 14.5V5.25l7-1.5v9.25" />
    <circle cx="6.5" cy="14.75" r="2" />
    <circle cx="13.5" cy="13.25" r="2" />
  </Svg>
);

export const ArchiveIcon = (p: IconProps) => (
  <Svg {...p}>
    <rect x="3" y="4" width="14" height="12" rx="2.25" />
    <path d="M3 8h14" />
    <path d="M9.25 8v2.5h1.5V8" />
  </Svg>
);

export const AppGenericIcon = (p: IconProps) => (
  <Svg {...p}>
    <rect x="3" y="3" width="6" height="6" rx="1.5" />
    <rect x="11" y="3" width="6" height="6" rx="1.5" />
    <rect x="3" y="11" width="6" height="6" rx="1.5" />
    <rect x="11" y="11" width="6" height="6" rx="1.5" />
  </Svg>
);

export const DocumentIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="M5.5 3.25h6l3 3v10.5a1.5 1.5 0 0 1-1.5 1.5h-7.5a1.5 1.5 0 0 1-1.5-1.5V4.75a1.5 1.5 0 0 1 1.5-1.5Z" />
    <path d="M11.25 3.5v3.25h3.25" />
    <path d="M7 10.5h6M7 13.5h4" />
  </Svg>
);

export const ImageIcon = (p: IconProps) => (
  <Svg {...p}>
    <rect x="3" y="4" width="14" height="12" rx="2.25" />
    <circle cx="7.25" cy="7.75" r="1.25" fill="currentColor" stroke="none" />
    <path d="M4 14.5 8.5 10l3 3 2-2 2.5 3.5" />
  </Svg>
);

export const FolderIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="M2.75 6a1.75 1.75 0 0 1 1.75-1.75h3.4l1.6 1.75h6A1.75 1.75 0 0 1 17.25 7.75v6.5A1.75 1.75 0 0 1 15.5 16h-11a1.75 1.75 0 0 1-1.75-1.75V6Z" />
  </Svg>
);

export const TopSpeedIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="M3.75 14a6.5 6.5 0 1 1 12.5 0" />
    <path d="M10 12.5 13.5 8.5" />
    <circle cx="10" cy="13" r="1.25" fill="currentColor" stroke="none" />
  </Svg>
);

export const SettingsIcon = (p: IconProps) => (
  <Svg {...p}>
    <circle cx="10" cy="10" r="2.75" />
    <path d="M10 3v1.75M10 15.25V17M3 10h1.75M15.25 10H17M5.05 5.05l1.25 1.25M13.7 13.7l1.25 1.25M14.95 5.05l-1.25 1.25M6.3 13.7l-1.25 1.25" />
  </Svg>
);

export const SearchIcon = (p: IconProps) => (
  <Svg {...p}>
    <circle cx="8.75" cy="8.75" r="5" />
    <path d="m12.75 12.75 3.75 3.75" />
  </Svg>
);

export const PlusIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="M10 4.25v11.5M4.25 10h11.5" />
  </Svg>
);

export const PauseIcon = (p: IconProps) => (
  <Svg {...p}>
    <rect x="5.5" y="4.25" width="3" height="11.5" rx="0.9" fill="currentColor" stroke="none" />
    <rect x="11.5" y="4.25" width="3" height="11.5" rx="0.9" fill="currentColor" stroke="none" />
  </Svg>
);

export const PlayIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="M6.25 4.75 15.5 10l-9.25 5.25V4.75Z" fill="currentColor" stroke="none" />
  </Svg>
);

export const ChevronDownIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="m5.5 7.75 4.5 4.5 4.5-4.5" />
  </Svg>
);

export const ChevronRightIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="m7.75 5.5 4.5 4.5-4.5 4.5" />
  </Svg>
);

export const InfoIcon = (p: IconProps) => (
  <Svg {...p}>
    <circle cx="10" cy="10" r="7.25" />
    <path d="M10 9.25v4.25" />
    <circle cx="10" cy="6.6" r="0.85" fill="currentColor" stroke="none" />
  </Svg>
);

export const DismissIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="m5.5 5.5 9 9M14.5 5.5l-9 9" />
  </Svg>
);

export const CopyIcon = (p: IconProps) => (
  <Svg {...p}>
    <rect x="7" y="6.5" width="8.5" height="10" rx="1.75" />
    <path d="M13 6.5V5.25A1.75 1.75 0 0 0 11.25 3.5h-5.5A1.75 1.75 0 0 0 4 5.25v7.5A1.75 1.75 0 0 0 5.75 14.5H7" />
  </Svg>
);

export const LinkIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="M8.25 11.75a3.5 3.5 0 0 0 4.95 0l2.1-2.1a3.5 3.5 0 0 0-4.95-4.95l-1.15 1.15" />
    <path d="M11.75 8.25a3.5 3.5 0 0 0-4.95 0l-2.1 2.1a3.5 3.5 0 0 0 4.95 4.95l1.15-1.15" />
  </Svg>
);

export const EyeIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="M2.5 10s2.75-4.75 7.5-4.75S17.5 10 17.5 10s-2.75 4.75-7.5 4.75S2.5 10 2.5 10Z" />
    <circle cx="10" cy="10" r="2.25" />
  </Svg>
);

export const LockIcon = (p: IconProps) => (
  <Svg {...p}>
    <rect x="4.5" y="9" width="11" height="7.5" rx="2" />
    <path d="M7 9V6.75a3 3 0 0 1 6 0V9" />
  </Svg>
);

export const OptionsIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="M3.5 6.5h13M3.5 13.5h13" />
    <circle cx="7.5" cy="6.5" r="1.75" fill="var(--pdm-canvas)" />
    <circle cx="12.5" cy="13.5" r="1.75" fill="var(--pdm-canvas)" />
  </Svg>
);

export const MoonIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="M15.75 12.25A6 6 0 0 1 7.75 4.25a6.25 6.25 0 1 0 8 8Z" />
  </Svg>
);

export const SunIcon = (p: IconProps) => (
  <Svg {...p}>
    <circle cx="10" cy="10" r="3.5" />
    <path d="M10 2.75v1.5M10 15.75v1.5M2.75 10h1.5M15.75 10h1.5M4.85 4.85l1.1 1.1M14.05 14.05l1.1 1.1M15.15 4.85l-1.1 1.1M5.95 14.05l-1.1 1.1" />
  </Svg>
);

export const ArrowDownSmallIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="M10 4v11.5M6 11.75 10 15.75l4-4" />
  </Svg>
);

export const RefreshIcon = (p: IconProps) => (
  <Svg {...p}>
    <path d="M15.75 10a5.75 5.75 0 1 1-1.6-4" />
    <path d="M15.75 3.75v3.5h-3.5" />
  </Svg>
);

export function CategoryGlyph({
  category,
  kind,
  size = 20,
  className,
}: {
  category: TaskCategory;
  kind?: TaskKind;
  size?: number;
  className?: string;
}) {
  if (kind === 'bittorrent') return <MagnetIcon size={size} className={className} />;
  if (kind === 'media_hls' || kind === 'media_dash') {
    return <VideoClipIcon size={size} className={className} />;
  }
  switch (category) {
    case 'video':
      return <VideoClipIcon size={size} className={className} />;
    case 'audio':
      return <MusicNoteIcon size={size} className={className} />;
    case 'archives':
      return <ArchiveIcon size={size} className={className} />;
    case 'software':
      return <AppGenericIcon size={size} className={className} />;
    case 'documents':
      return <DocumentIcon size={size} className={className} />;
    case 'images':
      return <ImageIcon size={size} className={className} />;
    default:
      return <FolderIcon size={size} className={className} />;
  }
}
