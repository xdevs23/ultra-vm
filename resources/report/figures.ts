export const gib = (bytes: number): string => (bytes / 1024 ** 3).toFixed(1);

export const percent = (value: number): string => `${value.toFixed(1)}%`;
