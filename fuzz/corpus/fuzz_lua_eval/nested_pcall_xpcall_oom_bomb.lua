return pcall(function() return xpcall(function() local s = 'a'; for i = 1, 25 do s = s .. s end; return #s end, function() end) end)
