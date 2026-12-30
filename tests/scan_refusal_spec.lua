---@diagnostic disable: undefined-field
local picker_ui

local notes

local function rust_stub()
  return setmetatable({}, {
    __index = function(_, key)
      return function(path)
        if
          key == 'fuzzy_search_files'
          or key == 'fuzzy_search_directories'
          or key == 'fuzzy_search_mixed'
          or key == 'init_file_picker'
          or key == 'get_scan_progress'
          or key == 'restart_index_in_path'
          or key == 'live_grep'
          or key == 'scan_files'
        then
          error('File picker not initialized')
        end
        if key == 'shorten_path' then return path end
        if key == 'is_git_status_refreshing' then return false end
        return nil
      end
    end,
  })
end

-- The suite normally runs against the built library. This host may not have
-- one; a stub still exercises the Lua refusal path the issue reports.
local function ensure_backend()
  if package.loaded['fff.rust'] then return end
  local ok = pcall(require, 'fff.rust')
  if ok then return end
  package.loaded['fff.rust'] = rust_stub()
  package.loaded['fff.fuzzy'] = nil
  package.loaded['fff.core'] = nil
end

local function list_text()
  local buf = picker_ui.state.list_buf
  if not buf or not vim.api.nvim_buf_is_valid(buf) then return '' end
  return table.concat(vim.api.nvim_buf_get_lines(buf, 0, -1, false), '\n')
end

local function open_at(path)
  notes = {}
  picker_ui = require('fff.picker_ui.picker_ui')
  picker_ui.open({ cwd = path })
  vim.wait(1000, function() return list_text():find('Refusing to index', 1, true) ~= nil end, 20)
end

local function assert_refusal(path, needle)
  for _, position in ipairs({ 'bottom', 'top' }) do
    require('fff.conf').get().layout.prompt_position = position
    require('fff.conf').get().base_path = path
    open_at(path)

    local shown = list_text()
    assert.is_truthy(shown:find(needle, 1, true), position .. ' picker showed: ' .. shown)
    local joined = table.concat(notes, '\n')
    assert.is_nil(joined:find('Refusing to index', 1, true), position .. ' notified: ' .. joined)
    assert.is_nil(joined:find('File picker not initialized', 1, true), position .. ' notified: ' .. joined)
    assert.is_nil(joined:find('Failed to search files', 1, true), position .. ' notified: ' .. joined)
    assert.is_nil(joined:find('Failed to initialize file picker', 1, true), position .. ' notified: ' .. joined)
    picker_ui.close()
  end
end

describe('scan refusal notice', function()
  local notify
  local saved

  before_each(function()
    vim.o.lines = 40
    vim.o.columns = 120
    ensure_backend()
    notify = vim.notify
    notes = {}
    vim.notify = function(msg) table.insert(notes, tostring(msg)) end

    local config = require('fff.conf').get()
    saved = {
      base_path = config.base_path,
      enable_home_dir_scanning = config.enable_home_dir_scanning,
      enable_fs_root_scanning = config.enable_fs_root_scanning,
      prompt_position = config.layout.prompt_position,
    }
    config.enable_home_dir_scanning = false
    config.enable_fs_root_scanning = false
    pcall(function() require('fff.core').mark_file_picker_uninitialized() end)
  end)

  after_each(function()
    pcall(function()
      if picker_ui then picker_ui.close() end
    end)
    vim.notify = notify
    local config = require('fff.conf').get()
    config.base_path = saved.base_path
    config.enable_home_dir_scanning = saved.enable_home_dir_scanning
    config.enable_fs_root_scanning = saved.enable_fs_root_scanning
    config.layout.prompt_position = saved.prompt_position
  end)

  it(
    'shows a home-directory refusal in the picker instead of vim.notify',
    function() assert_refusal(vim.fn.expand('$HOME'), 'Refusing to index home directory') end
  )

  it('shows a filesystem-root refusal in the picker instead of vim.notify', function()
    local root = vim.fn.has('win32') == 1 and 'C:/' or '/'
    assert_refusal(root, 'Refusing to index filesystem root')
  end)
end)
