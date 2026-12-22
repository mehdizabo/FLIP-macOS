-- Written by FLIP (Setup Tour, or Settings > Shortcuts). FLIP rewrites this
-- file when its shortcuts change: put your own changes in hyprland.lua.

local wheel = {{WHEEL_COMMAND}}

-- FLIP:IDLE
-- Open the wheel from anywhere.
hl.bind({{IDLE_KEYS}}, function() hl.exec_cmd(wheel) end, { description = "FLIP wheel" })
-- FLIP:END

-- FLIP:DRAG
-- Open the wheel by pressing a key while dragging a file. Wayland tells no
-- application about a drag until it is over its own window, so Hyprland
-- watches for it: left button held, pointer moved, and the press started on a
-- file manager. Every key and click still reaches the application.
local min_distance = 12 -- logical pixels, so a plain click does not count
local file_managers = { {{FILE_MANAGERS}} }
local start -- where the button went down on a file manager, nil otherwise

hl.bind("mouse:272", function()
  local window = hl.get_active_window()
  local class = window and window.class or ""
  start = file_managers[class:lower()] and hl.get_cursor_pos() or nil
end, { non_consuming = true })

hl.bind("mouse:272", function()
  start = nil
end, { release = true, non_consuming = true, ignore_mods = true })

hl.bind({{DRAG_KEY}}, function()
  local now = start and hl.get_cursor_pos()
  if now and math.abs(now.x - start.x) + math.abs(now.y - start.y) > min_distance then
    start = nil -- once per drag
    hl.exec_cmd(wheel)
  end
end, { non_consuming = true, description = "FLIP wheel while dragging a file" })
-- FLIP:END
