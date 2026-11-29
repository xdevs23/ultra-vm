import { readFileSync } from "node:fs";
import { parseArgs } from "node:util";
import { hostCpu, hostMemory, vmResources } from "./report/answers";
import { resourcesAsData } from "./report/resources";
import {
  type Published,
  describeMissingStatus,
  judgeStatus,
} from "./report/status";

const SECTIONS = {
  vm: vmResources,
  memory: hostMemory,
  cpu: hostCpu,
} satisfies Record<string, (published: Published) => string>;

type Section = keyof typeof SECTIONS;

const USAGE = `usage: isolated-vm-resources [--json] [${Object.keys(SECTIONS).join("|")}]`;

function isSection(name: string): name is Section {
  return Object.hasOwn(SECTIONS, name);
}

function readText(path: string): string | undefined {
  try {
    return readFileSync(path, "utf8");
  } catch (error) {
    if (error instanceof Error && "code" in error && error.code === "ENOENT") {
      return undefined;
    }
    throw error;
  }
}

function main(): number {
  const { values, positionals } = parseArgs({
    options: { json: { type: "boolean", default: false } },
    allowPositionals: true,
  });
  const [named, ...extra] = positionals;
  if (extra.length > 0 || (named !== undefined && !isSection(named))) {
    console.error(USAGE);
    return 2;
  }
  const path = process.env.ISOLATED_VM_HOST_STATUS;
  if (path === undefined) {
    console.error("This command works only inside an isolated-vm.");
    return 1;
  }
  const read = judgeStatus(readText(path), Date.now());
  if (read.outcome !== "current") {
    console.error(describeMissingStatus(read));
    return 1;
  }
  const sections: Section[] =
    named === undefined ? Object.keys(SECTIONS).filter(isSection) : [named];
  if (values.json) {
    const data = resourcesAsData(read.published);
    const output = named === undefined ? data : data[named];
    console.log(JSON.stringify(output, null, 2));
  } else {
    const text = sections.map((section) => SECTIONS[section](read.published));
    console.log(text.join("\n\n"));
  }
  return 0;
}

process.exitCode = main();
