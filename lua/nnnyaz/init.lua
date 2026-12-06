---nnnyaz.nvim: open nnnyaz in a floating Neovim terminal.
---
---The integration stays deliberately small: nnnyaz runs in picker mode with a
---temporary chooser file, and the plugin opens the selected paths in Neovim.
---Requires Neovim 0.9+ on Linux or macOS.
local M = {}

local defaults = {
    ---Executable name or argv prefix, e.g. { "cargo", "run", "--" }.
    command = "nnnyaz",
    ---Extra arguments passed before nnnyaz's own picker arguments.
    args = {},
    ---Start from the current buffer's file (the default) instead of only the cwd.
    start_from_file = true,
    ---Change Neovim's cwd when nnnyaz closes without a selection.
    change_neovim_cwd_on_close = false,
    ---Floating window geometry: a fraction of the editor, an absolute size when
    ---greater than 1, or { width = ..., height = ... }.
    floating_window_scaling_factor = 0.9,
    floating_window_border = "rounded",
    floating_window_zindex = nil,
    ---0-100, like :h winblend.
    floating_window_winblend = 0,
    ---Temporarily disable Neovim's mouse handling so nnnyaz receives mouse events.
    mouse = true,
    ---Image previews need direct terminal access. Neovim's terminal does not
    ---render kitty/sixel graphics, so they are off by default. Set to true when
    ---your terminal can pass graphics through Neovim.
    image_previews = false,
    ---Terminal-mode keymaps. Set to false to disable them all, or set an
    ---individual value to false to disable just that key.
    ---Passing Enter makes nnnyaz write its current selection or hovered entry to
    ---the chooser file, then quit.
    keymaps = {
        open_file_in_vertical_split = "<C-v>",
        open_file_in_horizontal_split = "<C-x>",
        open_file_in_tab = "<C-t>",
        send_to_quickfix_list = "<C-q>",
        change_working_directory = "<C-\\>",
    },
    ---Optional: called with the selected paths and details instead of opening
    ---them. Return true to suppress the default handling.
    on_select = nil,
}

M.config = vim.deepcopy(defaults)
M._active = nil
M._last_path = nil
M._commands_created = false

local function notify(message, level)
    vim.notify("nnnyaz: " .. message, level or vim.log.levels.INFO)
end

local function merge_config(opts)
    local config = vim.deepcopy(defaults)
    opts = opts or {}
    for key, value in pairs(opts) do
        if key == "keymaps" and value == false then
            config.keymaps = false
        elseif key == "keymaps" and type(value) == "table" then
            config.keymaps = vim.tbl_deep_extend("force", config.keymaps, value)
        else
            config[key] = value
        end
    end
    return config
end

local function executable(command)
    local exe = type(command) == "table" and command[1] or command
    return type(exe) == "string" and exe ~= "" and vim.fn.executable(exe) == 1
end

local function current_buffer_path()
    local buf = vim.api.nvim_get_current_buf()
    if vim.bo[buf].buftype ~= "" then
        return nil
    end

    local name = vim.api.nvim_buf_get_name(buf)
    if name == "" or name:match("^%a[%w+.-]*://") then
        return nil
    end

    name = vim.fn.fnamemodify(name, ":p")
    if vim.fn.filereadable(name) == 1 or vim.fn.isdirectory(name) == 1 then
        return name
    end
    return nil
end

local function start_path(opts, config)
    if opts.path then
        return vim.fn.fnamemodify(vim.fn.expand(opts.path), ":p")
    end
    if opts.cwd then
        return vim.fn.fnamemodify(vim.fn.expand(opts.cwd), ":p")
    end
    if config.start_from_file then
        local buffer_path = current_buffer_path()
        if buffer_path then
            return buffer_path
        end
    end
    return vim.fn.getcwd()
end

local function window_dimensions(config)
    local scale = config.floating_window_scaling_factor
    local function size(max, value)
        if value > 1 then
            return math.max(1, math.min(max, math.floor(value)))
        end
        return math.max(1, math.floor(max * value))
    end

    local width
    local height
    if type(scale) == "table" then
        width = size(vim.o.columns, scale.width or 0.9)
        height = size(vim.o.lines, scale.height or 0.9)
    else
        width = size(vim.o.columns, scale)
        height = size(vim.o.lines, scale)
    end

    local total_lines = vim.o.lines
    if vim.o.cmdheight == 0 then
        total_lines = total_lines - 1
    end
    return {
        width = width,
        height = height,
        row = math.max(0, math.floor((total_lines - height) / 2)),
        col = math.max(0, math.floor((vim.o.columns - width) / 2)),
    }
end

local function read_file(path)
    local handle = io.open(path, "rb")
    if not handle then
        return nil
    end
    local data = handle:read("*a")
    handle:close()
    return data
end

local function read_chooser(path)
    local data = read_file(path)
    if not data or data == "" then
        return {}
    end

    local paths = {}
    for item in data:gmatch("([^%z]+)") do
        paths[#paths + 1] = item
    end
    return paths
end

local function read_cwd(path)
    local data = read_file(path)
    if not data then
        return nil
    end
    return vim.trim(data)
end

local function escaped(path)
    return vim.fn.fnameescape(path)
end

local function open_in_current_window(paths)
    if #paths == 1 then
        vim.cmd.edit(escaped(paths[1]))
        return
    end
    local escaped_paths = vim.tbl_map(escaped, paths)
    vim.cmd("args " .. table.concat(escaped_paths, " "))
end

local function open_in_splits(paths, command)
    for _, path in ipairs(paths) do
        if vim.fn.isdirectory(path) == 0 then
            vim.cmd(command .. " " .. escaped(path))
        end
    end
end

local function open_in_quickfix(paths)
    local items = {}
    for _, path in ipairs(paths) do
        if vim.fn.isdirectory(path) == 1 and not path:match("/$") then
            path = path .. "/"
        end
        items[#items + 1] = {
            filename = path,
            text = path,
            lnum = 1,
            col = 1,
        }
    end
    vim.fn.setqflist({}, "r", { title = "nnnyaz", items = items })
    vim.cmd.copen()
end

local function open_paths(paths, action)
    if action == "vsplit" then
        open_in_splits(paths, "vsplit")
    elseif action == "split" then
        open_in_splits(paths, "split")
    elseif action == "tabedit" then
        open_in_splits(paths, "tabedit")
    elseif action == "quickfix" then
        open_in_quickfix(paths)
    else
        open_in_current_window(paths)
    end
end

local function finish(state, code)
    if state.done then
        return
    end
    state.done = true

    if M._active == state then
        M._active = nil
    end

    if state.augroup then
        pcall(vim.api.nvim_del_augroup_by_id, state.augroup)
    end

    if vim.api.nvim_win_is_valid(state.win) then
        pcall(vim.api.nvim_win_close, state.win, true)
    end
    if vim.api.nvim_buf_is_valid(state.buf) then
        pcall(vim.api.nvim_buf_delete, state.buf, { force = true })
    end

    if state.original_mouse ~= nil then
        vim.o.mouse = state.original_mouse
    end

    if vim.api.nvim_win_is_valid(state.prev_win) then
        vim.api.nvim_set_current_win(state.prev_win)
    end

    local paths = read_chooser(state.chooser)
    local last_directory = read_cwd(state.cwd_file)
    vim.fn.delete(state.chooser)
    vim.fn.delete(state.cwd_file)

    if #paths > 0 then
        M._last_path = paths[#paths]
    elseif last_directory and last_directory ~= "" then
        M._last_path = last_directory
    end

    local config = state.config
    if config.on_select then
        local handled = config.on_select(paths, {
            action = state.action,
            cwd = last_directory,
            code = code,
            start_path = state.start_path,
        })
        if handled then
            return
        end
    end

    if state.action == "cwd" then
        if last_directory and last_directory ~= "" then
            vim.cmd.cd(escaped(last_directory))
        end
        return
    end

    if #paths == 0 then
        if config.change_neovim_cwd_on_close and last_directory and last_directory ~= "" then
            vim.cmd.cd(escaped(last_directory))
        end
        return
    end

    open_paths(paths, state.action)
end

local function send_select(state, action)
    state.action = action
    if state.job and state.job > 0 then
        pcall(vim.api.nvim_chan_send, state.job, "\r")
    end
end

local function send_key(state, key, action)
    state.action = action
    if state.job and state.job > 0 then
        pcall(vim.api.nvim_chan_send, state.job, key)
    end
end

local function set_terminal_keymaps(state)
    local keymaps = state.config.keymaps
    if keymaps == false then
        return
    end

    local maps = {
        open_file_in_vertical_split = function()
            send_select(state, "vsplit")
        end,
        open_file_in_horizontal_split = function()
            send_select(state, "split")
        end,
        open_file_in_tab = function()
            send_select(state, "tabedit")
        end,
        send_to_quickfix_list = function()
            send_select(state, "quickfix")
        end,
        change_working_directory = function()
            send_key(state, "Q", "cwd")
        end,
    }

    for name, callback in pairs(maps) do
        local key = keymaps[name]
        if key then
            vim.keymap.set("t", key, callback, {
                buffer = state.buf,
                desc = "nnnyaz: " .. name:gsub("_", " "),
            })
        end
    end

    -- Keep <Esc> out of which-key and other global terminal-mode mappings.
    vim.keymap.set("t", "<Esc>", "<Esc>", { buffer = state.buf, nowait = true })
end

function M.open(opts)
    if type(opts) == "string" then
        opts = { path = opts }
    end
    opts = opts or {}

    if M._active and vim.api.nvim_win_is_valid(M._active.win) then
        vim.api.nvim_set_current_win(M._active.win)
        vim.cmd.startinsert()
        return
    end
    M._active = nil

    local config = M.config
    if not executable(config.command) then
        local exe = type(config.command) == "table" and config.command[1] or config.command
        notify("executable not found: " .. tostring(exe), vim.log.levels.ERROR)
        return
    end

    local start = start_path(opts, config)
    if start == "" then
        start = vim.fn.getcwd()
    end
    M._last_path = start

    local chooser = vim.fn.tempname()
    local cwd_file = vim.fn.tempname()
    local command = type(config.command) == "table" and vim.list_extend({}, config.command)
        or { config.command }
    vim.list_extend(command, config.args or {})
    vim.list_extend(command, {
        "--chooser-file",
        chooser,
        "--cwd-file",
        cwd_file,
        "--null",
    })
    command[#command + 1] = start

    local directory = vim.fn.isdirectory(start) == 1 and start or vim.fn.fnamemodify(start, ":h")
    if directory == "" then
        directory = vim.fn.getcwd()
    end

    local prev_win = vim.api.nvim_get_current_win()
    local dimensions = window_dimensions(config)
    local buf = vim.api.nvim_create_buf(false, true)
    local win_opts = {
        style = "minimal",
        relative = "editor",
        row = dimensions.row,
        col = dimensions.col,
        width = dimensions.width,
        height = dimensions.height,
        border = config.floating_window_border,
    }
    if config.floating_window_zindex ~= nil then
        win_opts.zindex = config.floating_window_zindex
    end

    local win = vim.api.nvim_open_win(buf, true, win_opts)
    vim.bo[buf].bufhidden = "hide"
    vim.bo[buf].swapfile = false
    vim.wo[win].winblend = config.floating_window_winblend or 0
    vim.wo[win].cursorline = false
    vim.wo[win].wrap = false

    local state = {
        buf = buf,
        win = win,
        prev_win = prev_win,
        chooser = chooser,
        cwd_file = cwd_file,
        config = config,
        start_path = start,
        action = "edit",
        done = false,
    }

    local original_mouse = vim.o.mouse
    if config.mouse then
        state.original_mouse = original_mouse
    end

    state.augroup = vim.api.nvim_create_augroup("nnnyaz-" .. buf, { clear = true })
    if config.mouse then
        vim.api.nvim_create_autocmd({ "TermEnter", "WinEnter" }, {
            group = state.augroup,
            buffer = buf,
            callback = function()
                vim.o.mouse = ""
            end,
        })
    end
    vim.api.nvim_create_autocmd("VimResized", {
        group = state.augroup,
        callback = function()
            if not vim.api.nvim_win_is_valid(win) then
                return
            end
            local resized = window_dimensions(config)
            pcall(vim.api.nvim_win_set_config, win, {
                relative = "editor",
                row = resized.row,
                col = resized.col,
                width = resized.width,
                height = resized.height,
            })
        end,
    })

    state.job = vim.fn.termopen(command, {
        cwd = directory,
        -- Skip nnnyaz's terminal-capability probes in Neovim's pty; they only
        -- wait for replies that never arrive and delay the first frame.
        env = (not config.image_previews and vim.env.NNNYAZ_IMAGE_PROTOCOL == nil)
                and { NNNYAZ_IMAGE_PROTOCOL = "none" }
            or nil,
        on_exit = vim.schedule_wrap(function(_, code)
            finish(state, code)
        end),
    })

    if state.job <= 0 then
        finish(state, 1)
        notify("failed to start " .. command[1], vim.log.levels.ERROR)
        return
    end

    M._active = state
    vim.bo[buf].filetype = "nnnyaz"
    set_terminal_keymaps(state)
    vim.schedule(function()
        if vim.api.nvim_win_is_valid(win) then
            vim.api.nvim_set_current_win(win)
            vim.cmd.startinsert()
        end
    end)
end

function M.toggle()
    if M._active and vim.api.nvim_win_is_valid(M._active.win) then
        vim.api.nvim_set_current_win(M._active.win)
        vim.cmd.startinsert()
        return
    end
    M.open({ path = M._last_path })
end

function M.setup(opts)
    M.config = merge_config(opts)
    return M.config
end

function M._create_commands()
    if M._commands_created then
        return
    end
    M._commands_created = true

    local subcommands = {
        cwd = function()
            M.open({ cwd = vim.fn.getcwd() })
        end,
        toggle = M.toggle,
    }

    vim.api.nvim_create_user_command("Nnnyaz", function(command)
        local name = command.fargs[1]
        if not name then
            M.open()
            return
        end
        local run = subcommands[name]
        if not run then
            notify(
                "unknown subcommand '" .. name .. "' (use :Nnnyaz, :Nnnyaz cwd, or :Nnnyaz toggle)",
                vim.log.levels.ERROR
            )
            return
        end
        run()
    end, {
        nargs = "*",
        desc = "Open nnnyaz (or :Nnnyaz cwd / :Nnnyaz toggle)",
        complete = function(lead)
            return vim.tbl_filter(function(name)
                return name:find(lead, 1, true) == 1
            end, vim.tbl_keys(subcommands))
        end,
    })
end

return M
