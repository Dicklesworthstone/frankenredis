local u = newproxy(true); local mt = getmetatable(u); mt.__len = function(a, b) return (a == u and b == nil) and 77 or -1 end; return #u
