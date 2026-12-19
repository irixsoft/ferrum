import { expect, test } from "bun:test";
import { sizeText } from "./size";

test("a size is shown with its unit spelled out", () => {
  expect(sizeText("600m")).toBe("600 MB");
  expect(sizeText("2g")).toBe("2 GB");
  expect(sizeText("2048k")).toBe("2048 KB");
});
