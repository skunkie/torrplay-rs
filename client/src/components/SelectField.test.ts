// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { fireEvent, render, screen } from "@testing-library/svelte";
import { expect, it, vi } from "vitest";

import SelectField from "./SelectField.svelte";

it("skips disabled options and keeps the highlighted choice when options are reordered", async () => {
  const onchange = vi.fn();
  const options = [
    { value: "one", label: "One" },
    { value: "two", label: "Two", disabled: true },
    { value: "three", label: "Three" },
  ];
  const { rerender } = render(SelectField, { label: "Number", value: "one", options, onchange });
  const trigger = screen.getByRole("combobox", { name: "Number" });
  await fireEvent.click(trigger);
  await fireEvent.keyDown(trigger, { key: "ArrowDown" });
  expect(screen.getByRole("option", { name: "Three" }).id).toBe(
    trigger.getAttribute("aria-activedescendant"),
  );
  expect(screen.getByRole("option", { name: "One" })).toHaveAttribute("aria-selected", "true");

  await rerender({ options: [...options].reverse() });
  expect(screen.getByRole("option", { name: "Three" }).id).toBe(
    trigger.getAttribute("aria-activedescendant"),
  );
  await fireEvent.keyDown(trigger, { key: "Enter" });
  expect(onchange).toHaveBeenCalledExactlyOnceWith("three");
  expect(trigger).toHaveFocus();
  expect(trigger).toHaveAttribute("aria-expanded", "false");
});
