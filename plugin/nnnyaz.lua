if vim.g.loaded_nnnyaz == 1 then
    return
end
vim.g.loaded_nnnyaz = 1

require("nnnyaz")._create_commands()
