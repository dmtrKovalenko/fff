local assert = require('luassert')
local fff = require('fff')

describe('mapped directory index', function()
  local tmp, root, index

  before_each(function()
    tmp = vim.fn.tempname()
    root = tmp .. '/project'
    index = tmp .. '/project.fff'
    vim.fn.mkdir(root, 'p')
    vim.fn.writefile({ 'original' }, root .. '/mapped_marker.rs')
    local config = require('fff.conf').get()
    config.base_path = root
    config.mapped_index = nil
    config.frecency.db_path = tmp .. '/frecency'
    config.history.db_path = tmp .. '/history'
  end)

  after_each(function()
    fff.clear_cache('all')
    vim.fn.delete(tmp, 'rf')
  end)

  it('reports a rejected index and scans the directory', function()
    local config = require('fff.conf').get()
    config.mapped_index = index
    vim.fn.writefile({ 'obsolete' }, index)
    local notify = vim.notify
    local reported = false
    ---@diagnostic disable-next-line: duplicate-set-field
    vim.notify = function(message, level)
      if level == vim.log.levels.ERROR and message:find('Failed to open saved index', 1, true) then reported = true end
    end
    local ok, result = pcall(fff.file_search, 'mapped_marker', { wait_for_index_ms = 10000 })
    vim.notify = notify
    assert.is_true(ok, tostring(result))
    assert.is_true(reported)
    assert.is_nil(config.mapped_index)
    assert.equals(1, #result.items)
  end)

  it('uses the saved file list and reads current contents', function()
    assert.equals(1, #fff.file_search('mapped_marker', { wait_for_index_ms = 10000 }).items)
    assert.is_true(fff.save_index(index) > 32)
    assert.is_true(fff.clear_cache('files'))
    vim.fn.writefile({ 'uniqueCurrentContents' }, root .. '/mapped_marker.rs')
    vim.fn.writefile({ 'late' }, root .. '/lateaddition.rs')
    require('fff.conf').get().mapped_index = index
    assert.equals(1, #fff.file_search('mapped_marker').items)
    assert.equals(0, #fff.file_search('lateaddition').items)
    assert.equals(1, #fff.content_search('uniqueCurrentContents').items)
  end)
end)
