<?

JsonObject obj = JsonObject()
obj["a"] = 10
obj["b"] = true
obj["c"] = "hello world"

JsonArray arr = JsonArray()
arr.push("hello world")
arr.push(12)
arr.push(10.5)
arr.push(true)
arr.push(false)
arr.push(null)

obj["d"] = arr

println(jsonEncode(jsonDecode(jsonEncode(obj))))

# {"d":["hello world",12,10.5,true,false,null],"c":"hello world","a":10,"b":true}