import { gib } from "./figures";

export interface Volume {
  path: string;
  size: number;
  available: number;
}

export const Space = {
  Vm: "vm",
  Image: "image",
  Project: "project",
  ImageAndProject: "imageAndProject",
} as const;

export type Space = (typeof Space)[keyof typeof Space];

const SPACE_NAMES: Record<Space, (volume: Volume) => string> = {
  [Space.Vm]: ({ path }) =>
    `The disk of this VM (${path}, with the Nix store, /tmp and /root)`,
  [Space.Image]: () => "The host disk with the disk image of this VM",
  [Space.Project]: ({ path }) =>
    `The host disk with the project share (${path})`,
  [Space.ImageAndProject]: ({ path }) =>
    `The host disk with both the disk image of this VM and the project share (${path})`,
};

export interface SpaceVolume {
  space: Space;
  volume: Volume;
}

export interface MemoryMount {
  path: string;
  used: number;
}

export function describeSpace(space: Space, volume: Volume): string {
  return SPACE_NAMES[space](volume);
}

export function describeVolume({ size, available }: Volume): string {
  return `${gib(size - available)} GiB used, ${gib(available)} GiB left of ${gib(size)} GiB`;
}

export function filesInMemoryTotal(mounts: MemoryMount[]): number {
  return mounts.reduce((sum, { used }) => sum + used, 0);
}
